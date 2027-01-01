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

#[cfg(all(test, any(target_os = "linux", all(windows, target_env = "gnu"))))]
pub(super) fn pump_fixture(session: &Instance<Session>, io: &StreamIo<'_>) -> i32 {
    let mut outputs = io::Outputs::new(io);
    let table = outputs.table(ptr::null());
    let api = session.module().extensions.protocol.session.unwrap();
    // SAFETY: session owns the policy and the table is live during pump.
    unsafe { (api.pump)(session.raw().as_ptr(), ptr::from_ref(&table).cast(), 1500) }
}
#[cfg(any(target_os = "linux", windows))]
pub(crate) mod peer;

const PAIR_ERROR: &str = "host-provider and session-provider must be selected together";
pub(crate) fn select(prefs: &mut Preferences) -> Result<Option<Box<dyn HostProvider>>> {
    match (prefs.select(Slot::Host)?, prefs.select(Slot::Session)?) {
        (None, None) => Ok(None),
        (Some(host), Some(session)) => {
            let host = Factory::<Host>::prepare(Slot::Host, host)?.open(Open::default())?;
            Ok(Some(Box::new(Package { host, session })))
        }
        _ => Err(PAIR_ERROR.into()),
    }
}

struct Package {
    host: Instance<Host>,
    session: Selection,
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
        if !self.host.module().allows(operation) {
            return Err("host operation was not authorized".into());
        }
        let f = self.host.module().extensions.protocol.call.unwrap();
        let name = CString::new(operation)?;
        #[cfg(any(target_os = "linux", windows))]
        if let Some(call) = self.host.module().extensions.protocol.call_connected
            && let Some(connection) = peer::resolve(self.host.module(), operation, request)?
        {
            let table = connection.table();
            // SAFETY: retain the approved connection and callback table for
            // exactly one synchronous invocation of the selected operation.
            return collect(out, limit, operation, |dest| unsafe {
                call(
                    self.host.raw().as_ptr(),
                    name.as_ptr(),
                    request.as_ptr(),
                    request.len(),
                    write,
                    dest,
                    ptr::from_ref(&table).cast(),
                )
            });
        }
        collect(out, limit, operation, |dest| unsafe {
            f(
                self.host.raw().as_ptr(),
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
        if options.launch_action.is_some() {
            return Err("This host provider does not support the selected launch action".into());
        }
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
                      "frame_version":1,"max_packet_bytes":streaming_compat::video::MAX_BYTES,
                      "max_packets":streaming_compat::video::MAX_PACKETS},
            "address":address,"app":app,"host":options.library_host,"resume":options.resume_requested,
            "mode":mode,"bitrate_kbps":options.bitrate_kbps,"profile":options.profile_name,
            "audio":options.stereo || options.channels.is_some() || options.channel_layout.is_some(),"channels":options.channels,"channel_mask":options.channel_layout,
            "host_speakers":options.host_speakers,"invocation":invocation,
        }))?;
        let mut handoff = Vec::new();
        self.call("authorize", &request, &mut handoff, 1024 * 1024)?;
        // Discovery, pairing and library actions never need a session library.
        let session =
            Factory::<Session>::prepare(Slot::Session, self.session)?.open(Open::default())?;
        let (tx, rx) = sync_channel(256);
        let events = Events {
            tx,
            failed: Arc::default(),
        };
        Ok(Box::new(Native {
            session,
            #[cfg(any(target_os = "linux", windows))]
            peer: None,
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
    #[cfg(any(target_os = "linux", windows))]
    peer: Option<peer::ProtocolPeer>,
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
        let api = self.session.module().extensions.protocol.session.unwrap();
        let mut bytes = Vec::new();
        #[cfg(any(target_os = "linux", windows))]
        {
            self.peer = peer::resolve(self.session.module(), "negotiate", &self.request)?;
        }
        collect(&mut bytes, 65536, "negotiation", |dest| unsafe {
            #[cfg(any(target_os = "linux", windows))]
            if let Some(connection) = &self.peer
                && let Some(negotiate) = self
                    .session
                    .module()
                    .extensions
                    .protocol
                    .negotiate_connected
            {
                let table = connection.table();
                return negotiate(
                    self.session.raw().as_ptr(),
                    self.request.as_ptr(),
                    self.request.len(),
                    self.handoff.as_ptr(),
                    self.handoff.len(),
                    write,
                    dest,
                    ptr::from_ref(&table).cast(),
                );
            }
            (api.negotiate)(
                self.session.raw().as_ptr(),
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
    fn desktop(&self, allow_input: bool) -> crate::desktop::Link {
        let tx = self.events.clone();
        crate::desktop::Link::new(
            move |m| tx.send(m),
            if self.contacts { || true } else { || false },
            allow_input,
        )
    }
    fn run(self: Box<Self>, io: StreamIo<'_>) -> Result<()> {
        let f = self.session.module().extensions.protocol.session.unwrap();
        let ctx = self.session.raw().as_ptr();
        let mut outputs = io::Outputs::new(&io);
        #[cfg(any(target_os = "linux", windows))]
        let table = self.peer.as_ref().map(peer::ProtocolPeer::table);
        #[cfg(any(target_os = "linux", windows))]
        let peer = table
            .as_ref()
            .map_or(ptr::null(), |p| ptr::from_ref(p).cast());
        #[cfg(not(any(target_os = "linux", windows)))]
        let peer = ptr::null();
        let api = outputs.table(peer);
        if io.cancellation.stopped() {
            return Ok(());
        }
        let start = unsafe { (f.start)(ctx, ptr::from_ref(&api).cast()) };
        if start != 0 {
            return Err(format!("session start failed ({start})").into());
        }
        // A separate scope ensures release reports reach the provider before stop.
        let send = || -> Result<()> {
            if self.events.failed.load(Ordering::Acquire) {
                return Err("session input queue overflow".into());
            }
            for data in self.rx.try_iter().take(256) {
                if unsafe { (f.event)(ctx, ptr::from_ref(&api).cast(), data.as_ptr(), data.len()) }
                    != 0
                {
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
                match unsafe {
                    (f.pump)(ctx, ptr::from_ref(&api).cast(), budget.as_micros() as u64)
                } {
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
        unsafe { (f.stop)(ctx, ptr::from_ref(&api).cast()) };
        result
    }
}
