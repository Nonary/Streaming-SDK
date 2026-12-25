//! C adapter for stream_provider.h. Only a trusted package selects code.
//! Host replies for authorization never go to the launcher or logs.
use super::*;
use crate::session::{
    Options,
    provider::{HostProvider, Plan, SessionProvider, StreamIo},
};
use crate::{Catalog, Discovery, HostStatus, hosts};
use serde_json::json;
use std::{
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
};
mod io;
use io::Io;

type WriteFn = unsafe extern "C" fn(Context, *const u8, usize) -> i32;
type Call = unsafe extern "C" fn(Context, *const c_char, *const u8, usize, WriteFn, Context) -> i32;
type Negotiate =
    unsafe extern "C" fn(Context, *const u8, usize, *const u8, usize, WriteFn, Context) -> i32;
type Start = unsafe extern "C" fn(Context, *const Io) -> i32;
type Pump = unsafe extern "C" fn(Context, *const Io, u64) -> i32;
type Event = unsafe extern "C" fn(Context, *const Io, *const u8, usize) -> i32;
type Stop = unsafe extern "C" fn(Context, *const Io);

#[repr(C)]
struct HostTable {
    base: Table,
    call: Option<Call>,
}
#[repr(C)]
struct SessionTable {
    base: Table,
    negotiate: Option<Negotiate>,
    start: Option<Start>,
    pump: Option<Pump>,
    event: Option<Event>,
    stop: Option<Stop>,
}
#[derive(Default)]
pub(super) struct Callbacks {
    call: Option<Call>,
    session: Option<SessionFns>,
}
#[derive(Clone, Copy)]
struct SessionFns {
    negotiate: Negotiate,
    start: Start,
    pump: Pump,
    event: Event,
    stop: Stop,
}

pub(super) unsafe fn load(p: *const Table, slot: Slot) -> Result<Callbacks> {
    let mut callbacks = Callbacks::default();
    let size = unsafe { (*p).size as usize };
    match slot {
        Slot::Host if size >= size_of::<HostTable>() => {
            callbacks.call =
                Some(unsafe { (*p.cast::<HostTable>()).call }.ok_or("missing host call")?);
        }
        Slot::Session if size >= size_of::<SessionTable>() => {
            let t = unsafe { &*p.cast::<SessionTable>() };
            callbacks.session = Some(SessionFns {
                negotiate: t.negotiate.ok_or("missing session negotiation")?,
                start: t.start.ok_or("missing session start")?,
                pump: t.pump.ok_or("missing session pump")?,
                event: t.event.ok_or("missing session event")?,
                stop: t.stop.ok_or("missing session stop")?,
            });
        }
        Slot::Host | Slot::Session => return Err("short protocol provider table".into()),
        _ => (),
    }
    Ok(callbacks)
}

const PAIR_ERROR: &str = "host-provider and session-provider must be selected together";
pub(super) fn check_pair() -> Result<()> {
    if Slot::Host.beside_backend()?.is_some() != Slot::Session.beside_backend()?.is_some() {
        return Err(PAIR_ERROR.into());
    }
    Ok(())
}
pub(crate) fn select(prefs: &mut Preferences) -> Result<Option<Box<dyn HostProvider>>> {
    match (
        Factory::<Host>::select(prefs)?,
        Factory::<Session>::select(prefs)?,
    ) {
        (None, None) => Ok(None),
        (Some(host), Some(session)) => {
            let host = host.open(Open::default())?;
            Ok(Some(Box::new(Package { host, session })))
        }
        _ => Err(PAIR_ERROR.into()),
    }
}

struct Package {
    host: Instance<Host>,
    session: Factory<Session>,
}

struct Destination<'a> {
    out: &'a mut dyn Write,
    remaining: u64,
    failed: bool,
}
unsafe extern "C" fn write(dest: Context, data: *const u8, n: usize) -> i32 {
    // SAFETY: destination lives on the calling stack until the provider returns.
    let sink = unsafe { &mut *dest.cast::<Destination<'_>>() };
    if n == 0 {
        return 0;
    }
    if sink.failed
        || data.is_null()
        || n > isize::MAX as usize
        || n as u64 > sink.remaining
        || sink
            .out
            .write_all(unsafe { std::slice::from_raw_parts(data, n) })
            .is_err()
    {
        sink.failed = true;
        return -1;
    }
    sink.remaining -= n as u64;
    0
}
fn collect(
    out: &mut dyn Write,
    remaining: u64,
    operation: &str,
    f: impl FnOnce(Context) -> i32,
) -> Result<()> {
    let mut dest = Destination {
        out,
        remaining,
        failed: false,
    };
    let rc = f(ptr::from_mut(&mut dest).cast());
    if dest.failed || rc != 0 {
        return Err(format!("protocol provider failed {operation} ({rc})").into());
    }
    Ok(())
}

impl Package {
    // UI operations use the same arguments as the CLI. Keep their replies
    // bounded and separate from the private session authorization handoff.
    fn reply(&self, operation: &str, args: &[&str], limit: u64) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        self.call(operation, &serde_json::to_vec(args)?, &mut data, limit)?;
        Ok(data)
    }

    fn call(&self, operation: &str, request: &[u8], out: &mut dyn Write, limit: u64) -> Result<()> {
        let f = self.host.module.extensions.protocol.call.unwrap();
        let name = CString::new(operation)?;
        collect(out, limit, operation, |dest| unsafe {
            f(
                self.host.context.as_ptr(),
                name.as_ptr(),
                request.as_ptr(),
                request.len(),
                write,
                dest,
            )
        })
    }
}
impl HostProvider for Package {
    fn discover(&self) -> Result<Discovery> {
        hosts::discovery(&self.reply("discover", &[], 65536)?)
    }

    fn status(&self, address: &str) -> Result<HostStatus> {
        hosts::status(&self.reply("ui-status-v1", &[address], 2048)?)
    }

    fn pair_host(&self, address: &str, _: &dyn Fn(&str)) -> Result<()> {
        self.reply("ui-pair-v1", &[address], 65536)?;
        Ok(())
    }

    fn catalog(&self, address: &str) -> Result<Catalog> {
        let reply = self.reply("ui-library-v3", &[address], 8 * 1024 * 1024)?;
        hosts::catalog(address, &reply)
    }

    fn cover(&self, address: &str, id: &str, identity_hex: &str) -> Result<Vec<u8>> {
        self.reply("ui-cover-v2", &[address, id, identity_hex], 8 * 1024 * 1024)
    }

    fn quit(&self, address: &str, id: &str, identity_hex: &str) -> Result<()> {
        self.reply("ui-quit-session-v1", &[address, id, identity_hex], 65536)?;
        Ok(())
    }

    fn command(&mut self, args: &[&str]) -> Result<()> {
        let request = serde_json::to_vec(&args[1..])?;
        self.call(args[0], &request, &mut std::io::stdout().lock(), u64::MAX)
    }
    fn authorize(
        self: Box<Self>,
        address: &str,
        app: &str,
        options: &mut Options,
        _: &mut Preferences,
    ) -> Result<Box<dyn SessionProvider>> {
        let invocation = options
            .invocation
            .as_deref()
            .map(serde_json::from_slice::<serde_json::Value>)
            .transpose()
            .map_err(|_| "invalid invocation")?;
        let mode = options
            .mode
            .map(|m| json!({"width":m.width,"height":m.height,"fps":m.fps}));
        let request = serde_json::to_vec(&json!({
            "viewer":{"max_video_bytes":crate::video::MAX_UNIT_BYTES, "max_pixels":crate::video::MAX_PIXELS,
                      "frame_version":1,"max_packet_bytes":stream_compat::video::MAX_BYTES,
                      "max_packets":stream_compat::video::MAX_PACKETS},
            "address":address,"app":app,"host":options.library_host,"resume":options.resume_requested,
            "mode":mode,"bitrate_kbps":options.bitrate_kbps,"profile":options.profile_name,
            "audio":options.stereo || options.channels.is_some() || options.channel_layout.is_some(),"channels":options.channels,"channel_mask":options.channel_layout,
            "host_speakers":options.host_speakers,"invocation":invocation,
        }))?;
        let mut handoff = Vec::new();
        self.call("authorize", &request, &mut handoff, 1024 * 1024)?;
        let session = self.session.open(Open::default())?;
        let (tx, rx) = sync_channel(256);
        let events = Events {
            tx,
            failed: Arc::default(),
        };
        Ok(Box::new(Native {
            session,
            request,
            handoff,
            events,
            rx,
            contacts: false,
        }))
    }
}

#[derive(Clone)]
pub(crate) struct Events {
    tx: SyncSender<Vec<u8>>,
    failed: Arc<AtomicBool>,
}
impl Events {
    pub(crate) fn send(&self, event: impl serde::Serialize) -> bool {
        if serde_json::to_vec(&event).is_ok_and(|v| self.tx.try_send(v).is_ok()) {
            return true;
        }
        // Never silently lose a key-up and leave the session active.
        self.failed.store(true, Ordering::Release);
        false
    }
}
struct Native {
    session: Instance<Session>,
    request: Vec<u8>,
    handoff: Vec<u8>,
    events: Events,
    rx: Receiver<Vec<u8>>,
    contacts: bool,
}
// SAFETY: session-provider/1 explicitly requires this one exclusive transfer.
// No other media role can move, and the instance is never accessed concurrently.
unsafe impl Send for Native {}

#[derive(serde::Deserialize)]
struct Description {
    video: serde_json::Value,
    #[serde(default)]
    contacts: bool,
}
#[derive(serde::Deserialize)]
struct Video {
    width: u32,
    height: u32,
    fps: u32,
    profile: String,
}

impl SessionProvider for Native {
    fn negotiate(&mut self, options: &mut Options) -> Result<Plan> {
        let api = self.session.module.extensions.protocol.session.unwrap();
        let mut bytes = Vec::new();
        collect(&mut bytes, 65536, "negotiation", |dest| unsafe {
            (api.negotiate)(
                self.session.context.as_ptr(),
                self.request.as_ptr(),
                self.request.len(),
                self.handoff.as_ptr(),
                self.handoff.len(),
                write,
                dest,
            )
        })?;
        self.handoff = Vec::new();
        let d: Description =
            serde_json::from_slice(&bytes).map_err(|_| "invalid session description")?;
        self.contacts = d.contacts;
        let video = if d.video.is_null() {
            None
        } else {
            let v: Video =
                serde_json::from_value(d.video).map_err(|_| "invalid negotiated video")?;
            let mode = Mode::parse(&format!("{}x{}x{}", v.width, v.height, v.fps))?;
            let profile = Profile::parse(&v.profile).ok_or("unsupported local decoder profile")?;
            if profile != options.decoder.profile() {
                if !matches!(options.decoder, crate::video::DecodePreference::Software) {
                    return Err("incompatible negotiated decoder profile".into());
                }
                options.decoder = crate::video::DecodePreference::explicit(&v.profile)?;
            }
            Some(mode)
        };
        Ok(Plan {
            video,
            resume: options.resume_requested.unwrap_or(false),
            ..Default::default()
        })
    }
    fn desktop(&self) -> crate::desktop::Link {
        let tx = self.events.clone();
        crate::desktop::Link::new(
            move |m| tx.send(m),
            if self.contacts { || true } else { || false },
        )
    }
    fn run(self: Box<Self>, io: StreamIo<'_>) -> Result<()> {
        let f = self.session.module.extensions.protocol.session.unwrap();
        let ctx = self.session.context.as_ptr();
        let mut outputs = io::Outputs::new(&io);
        let api = outputs.table();
        if io.cancellation.stopped() {
            return Ok(());
        }
        let start = unsafe { (f.start)(ctx, &api) };
        if start != 0 {
            return Err(format!("session start failed ({start})").into());
        }
        // A separate scope ensures release reports reach the provider before stop.
        let send = || -> Result<()> {
            if self.events.failed.load(Ordering::Acquire) {
                return Err("session input queue overflow".into());
            }
            for data in self.rx.try_iter().take(256) {
                if unsafe { (f.event)(ctx, &api, data.as_ptr(), data.len()) } != 0 {
                    return Err("session rejected viewer event".into());
                }
            }
            Ok(())
        };
        let result = (|| -> Result<()> {
            let capture = io.connected()?;
            #[cfg(sdl_controllers)]
            let mut pads =
                crate::input::protocol_route(io.pad, io.pad_feed.clone(), self.events.clone());
            let mut presented = 0;
            #[cfg(sdl_controllers)]
            let mut next_poll = std::time::Instant::now();
            let outcome = loop {
                if io.cancellation.stopped() {
                    break Ok(());
                }
                if io.progress.request_idr.swap(false, Ordering::AcqRel) {
                    self.events.send(json!({"kind":"refresh"}));
                }
                let n = io.progress.presented.load(Ordering::Acquire);
                if n != presented {
                    presented = n;
                    self.events.send(json!({"kind":"presented","count":n}));
                }
                #[cfg(sdl_controllers)]
                if io.video.is_some() && std::time::Instant::now() >= next_poll {
                    if pads.poll() {
                        break Ok(());
                    }
                    if pads.take_stats_toggle() {
                        io.progress.stats_toggle.store(true, Ordering::Release);
                    }
                    next_poll = std::time::Instant::now() + std::time::Duration::from_millis(5);
                }
                if let Err(e) = send() {
                    break Err(e);
                }
                let before = std::time::Instant::now();
                let budget = std::time::Duration::from_millis(5);
                match unsafe { (f.pump)(ctx, &api, budget.as_micros() as u64) } {
                    0 => std::thread::park_timeout(budget.saturating_sub(before.elapsed())),
                    2 => (),
                    1 => break Ok(()),
                    code => break Err(format!("session pump failed ({code})").into()),
                }
            };
            #[cfg(sdl_controllers)]
            if io.video.is_some() {
                pads.stop();
            }
            drop(capture);
            outcome.and_then(|_| send())
        })();
        unsafe { (f.stop)(ctx, &api) };
        result
    }
}
