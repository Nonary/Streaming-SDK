//! Typed session-hooks/1 ABI. A fresh instance and queues per connection.
use super::*;
use std::sync::mpsc::SyncSender;

#[repr(C)]
#[derive(Default, Copy, Clone)]
pub(crate) struct Clock {
    pub position: u64,
    pub time_us: u64,
    pub rate: u32,
    pub discontinuity: u32,
}
#[repr(C)]
#[derive(Copy, Clone)]
pub(crate) struct Arrival {
    pub frame: u32,
    pub rtp: u32,
    pub bytes: u32,
    pub idr: u32,
    pub rtt_ms: u32,
    pub variance_ms: u32,
    pub first_us: u64,
    pub assembled_us: u64,
}
#[repr(C)]
#[derive(Copy, Clone)]
pub(crate) struct Decoded {
    pub frame: u32,
    pub rtp: u32,
    pub submitted_us: u64,
    pub output_us: u64,
}
#[repr(C)]
#[derive(Default, Copy, Clone)]
pub(crate) struct Presentation {
    pub id: u64,
    pub time_us: u64,
    pub observed_us: u64,
    pub kind: u32,
    pub frame: u32,
    pub rtp: u32,
    pub accepted: u32,
    pub present_refresh: u32,
    pub sync_refresh: u32,
}
#[repr(C)]
#[derive(Default)]
struct Proposal {
    tag: u32,
    message: u32,
    length: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Callbacks {
    connected: Option<unsafe extern "C" fn(Context, *const u8, usize)>,
    block: Option<unsafe extern "C" fn(Context, *const [u32; 8])>,
    arrival: Option<unsafe extern "C" fn(Context, *const Arrival, *const u8)>,
    decoded: Option<unsafe extern "C" fn(Context, *const Decoded)>,
    presentation: Option<unsafe extern "C" fn(Context, *const Presentation)>,
    clock: Option<unsafe extern "C" fn(Context, *const Clock)>,
    message: Option<unsafe extern "C" fn(Context, u32, *const u8, usize)>,
    poll: Option<unsafe extern "C" fn(Context, u64, *mut Proposal, *mut u8, u32) -> i32>,
    result: Option<unsafe extern "C" fn(Context, u32, i32, *const u8, usize)>,
    gap: Option<unsafe extern "C" fn(Context, u64)>,
}
#[repr(C)]
struct Hooks {
    base: Table,
    callbacks: Callbacks,
}

#[repr(C)]
#[derive(Default, Copy, Clone)]
pub(crate) struct Counters {
    pub outcomes: [[u64; 5]; 4],
    pub wire_bytes: u64,
    pub datagrams: u64,
    pub invalid: u64,
    pub late: u64,
    pub reordered: u64,
    pub duplicates: u64,
    pub idr_requests: u64,
    pub rfi_requests: u64,
    pub assembled: u64,
    pub decoded: u64,
    pub decode_us: u64,
    pub queue_depth: u64,
    pub queue_drops: u64,
    pub skipped: u64,
    pub decode_errors: u64,
    pub frames_complete: u64,
    pub frames_recovered: u64,
    pub frames_lost: u64,
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Facts {
    prepare: Option<unsafe extern "C" fn(Context, *const u8, usize) -> i32>,
    counters: Option<unsafe extern "C" fn(Context, *const Counters)>,
}
#[repr(C)]
struct Extended {
    hooks: Hooks,
    facts: Facts,
}
#[derive(Clone, Copy)]
pub(super) struct Loaded {
    cb: Callbacks,
    facts: Facts,
    extended: bool,
}
pub(super) unsafe fn load(table: *const Table) -> Result<Loaded> {
    // SAFETY: trusted package exports a static table with this checked prefix.
    if unsafe { (*table).size } < size_of::<Hooks>() as u32 {
        return Err("short session hook table".into());
    }
    let cb = unsafe { (*table.cast::<Hooks>()).callbacks };
    if cb.poll.is_some() != cb.result.is_some() {
        return Err("poll and result must be paired".into());
    }
    let extended = unsafe { (*table).capabilities } & 128 != 0;
    let facts = if extended {
        if unsafe { (*table).size } < size_of::<Extended>() as u32 {
            return Err("short extended session table".into());
        }
        unsafe { (*table.cast::<Extended>()).facts }
    } else {
        Facts::default()
    };
    Ok(Loaded {
        cb,
        facts,
        extended,
    })
}
#[derive(Clone)]
pub(crate) enum Event {
    Presentation(Presentation),
    Block([u32; 8]),
    Arrival(Arrival, Vec<u8>),
    Decoded(Decoded),
    Clock(Clock),
    Message(u16, Vec<u8>),
    Sent(u32, bool),
}
pub(crate) struct Send {
    pub tag: u32,
    pub kind: u32,
    pub body: Vec<u8>,
}

impl Instance<Stream> {
    pub fn start(selection: Selection, mode: Mode, profile: Profile) -> Result<Self> {
        Factory::<Stream>::prepare(Slot::SessionHooks, selection)?.open(Open::video(mode, profile))
    }
    fn cb(&self) -> Callbacks {
        self.module.extensions.hooks.unwrap().cb
    }
    pub fn can_prepare(&self) -> bool {
        self.module
            .extensions
            .hooks
            .unwrap()
            .facts
            .prepare
            .is_some()
    }
    pub fn prepare(&mut self, reply: &[u8]) -> i32 {
        let f = self.module.extensions.hooks.unwrap().facts.prepare.unwrap();
        unsafe { f(self.context.as_ptr(), reply.as_ptr(), reply.len()) }
    }
    pub fn counters(&mut self, snapshot: impl FnOnce() -> Counters) {
        if let Some(f) = self.module.extensions.hooks.unwrap().facts.counters {
            unsafe { f(self.context.as_ptr(), &snapshot()) }
        }
    }
    pub fn connected(&mut self, context: &[u8]) {
        if let Some(f) = self.cb().connected {
            unsafe { f(self.context.as_ptr(), context.as_ptr(), context.len()) }
        }
    }
    fn result(&mut self, tag: u32, ok: bool, body: &[u8]) {
        if let Some(f) = self.cb().result {
            unsafe {
                f(
                    self.context.as_ptr(),
                    tag,
                    ok.into(),
                    body.as_ptr(),
                    body.len(),
                )
            }
        }
    }
    pub fn gap(&mut self, count: u64) {
        if count > 0
            && let Some(f) = self.cb().gap
        {
            unsafe { f(self.context.as_ptr(), count) }
        }
    }
    pub fn dispatch(&mut self, event: Event) {
        let c = self.context.as_ptr();
        let cb = self.cb();
        // SAFETY: all referenced values live through their synchronous callbacks.
        unsafe {
            match event {
                Event::Block(v) => {
                    if let Some(f) = cb.block {
                        f(c, &v)
                    }
                }
                Event::Arrival(v, data) => {
                    if let Some(f) = cb.arrival {
                        f(
                            c,
                            &v,
                            if data.is_empty() {
                                ptr::null()
                            } else {
                                data.as_ptr()
                            },
                        )
                    }
                }
                Event::Decoded(v) => {
                    if let Some(f) = cb.decoded {
                        f(c, &v)
                    }
                }
                Event::Presentation(v) => {
                    if (v.kind < 3 || self.module.extensions.hooks.unwrap().extended)
                        && let Some(f) = cb.presentation
                    {
                        f(c, &v)
                    }
                }
                Event::Clock(v) => {
                    if let Some(f) = cb.clock {
                        f(c, &v)
                    }
                }
                Event::Message(id, data) => {
                    if let Some(f) = cb.message {
                        f(c, id.into(), data.as_ptr(), data.len())
                    }
                }
                Event::Sent(tag, ok) => self.result(tag, ok, &[]),
            }
        }
    }
    pub fn poll(
        &mut self,
        now: u64,
        buf: &mut [u8],
        tx: &SyncSender<Send>,
        permit: impl FnOnce(u32, usize) -> bool,
        call: impl FnOnce(&[u8]) -> Result<Vec<u8>>,
    ) {
        let Some(f) = self.cb().poll else { return };
        let mut out = Proposal::default();
        let kind = unsafe {
            f(
                self.context.as_ptr(),
                now,
                &mut out,
                buf.as_mut_ptr(),
                buf.len() as u32,
            )
        };
        if kind == 0 {
            return;
        }
        if let Some(data) = buf.get(..out.length as usize) {
            match kind {
                1 if data.len() <= 65500 && permit(out.message, data.len()) => {
                    if tx
                        .try_send(Send {
                            tag: out.tag,
                            kind: out.message,
                            body: data.to_vec(),
                        })
                        .is_ok()
                    {
                        return;
                    }
                }
                2 => {
                    if let Ok(reply) = call(data) {
                        self.result(out.tag, true, &reply);
                        return;
                    }
                }
                _ => (),
            }
        }
        self.result(out.tag, false, &[]);
    }
}
