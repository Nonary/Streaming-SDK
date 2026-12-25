//! Validate the host and session tables. Stream I/O stays with the app.
use super::*;

type WriteFn = unsafe extern "C" fn(Context, *const u8, usize) -> i32;
type Call = unsafe extern "C" fn(Context, *const c_char, *const u8, usize, WriteFn, Context) -> i32;
type Negotiate =
    unsafe extern "C" fn(Context, *const u8, usize, *const u8, usize, WriteFn, Context) -> i32;
type Start = unsafe extern "C" fn(Context, *const c_void) -> i32;
type Pump = unsafe extern "C" fn(Context, *const c_void, u64) -> i32;
type Event = unsafe extern "C" fn(Context, *const c_void, *const u8, usize) -> i32;
type Stop = unsafe extern "C" fn(Context, *const c_void);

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
pub struct Callbacks {
    pub call: Option<Call>,
    pub session: Option<SessionFns>,
}
#[derive(Clone, Copy)]
pub struct SessionFns {
    pub negotiate: Negotiate,
    pub start: Start,
    pub pump: Pump,
    pub event: Event,
    pub stop: Stop,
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
