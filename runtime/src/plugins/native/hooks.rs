//! Typed session-hooks/1 ABI. A fresh instance and queues per connection.
use super::*;
use std::sync::mpsc::SyncSender;

pub(crate) use streaming_plugins::native::hooks::{
    Arrival, Clock, Counters, Decoded, Presentation,
};
use streaming_plugins::native::hooks::{Callbacks, Proposal};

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
        Factory::<Stream>::prepare(Slot::SessionHooks, selection)?.open(video_open(mode, profile))
    }
    fn cb(&self) -> Callbacks {
        self.module().extensions.hooks.unwrap().cb
    }
    pub fn can_prepare(&self) -> bool {
        self.module()
            .extensions
            .hooks
            .unwrap()
            .facts
            .prepare
            .is_some()
    }
    pub fn prepare(&mut self, reply: &[u8]) -> i32 {
        let f = self
            .module()
            .extensions
            .hooks
            .unwrap()
            .facts
            .prepare
            .unwrap();
        unsafe { f(self.raw().as_ptr(), reply.as_ptr(), reply.len()) }
    }
    pub fn counters(&mut self, snapshot: impl FnOnce() -> Counters) {
        if let Some(f) = self.module().extensions.hooks.unwrap().facts.counters {
            unsafe { f(self.raw().as_ptr(), &snapshot()) }
        }
    }
    pub fn connected(&mut self, context: &[u8]) {
        if let Some(f) = self.cb().connected {
            unsafe { f(self.raw().as_ptr(), context.as_ptr(), context.len()) }
        }
    }
    fn result(&mut self, tag: u32, ok: bool, body: &[u8]) {
        if let Some(f) = self.cb().result {
            unsafe {
                f(
                    self.raw().as_ptr(),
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
            unsafe { f(self.raw().as_ptr(), count) }
        }
    }
    pub fn dispatch(&mut self, event: Event) {
        let c = self.raw().as_ptr();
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
                    if (v.kind < 3 || self.module().extensions.hooks.unwrap().extended)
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
                self.raw().as_ptr(),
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
