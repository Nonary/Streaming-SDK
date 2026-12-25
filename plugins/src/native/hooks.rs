//! Session hooks. Payloads are borrowed for one callback.
use super::*;

#[repr(C)]
#[derive(Default, Copy, Clone)]
pub struct Clock {
    pub position: u64,
    pub time_us: u64,
    pub rate: u32,
    pub discontinuity: u32,
}
#[repr(C)]
#[derive(Copy, Clone)]
pub struct Arrival {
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
pub struct Decoded {
    pub frame: u32,
    pub rtp: u32,
    pub submitted_us: u64,
    pub output_us: u64,
}
#[repr(C)]
#[derive(Default, Copy, Clone)]
pub struct Presentation {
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
pub struct Proposal {
    pub tag: u32,
    pub message: u32,
    pub length: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Callbacks {
    pub connected: Option<unsafe extern "C" fn(Context, *const u8, usize)>,
    pub block: Option<unsafe extern "C" fn(Context, *const [u32; 8])>,
    pub arrival: Option<unsafe extern "C" fn(Context, *const Arrival, *const u8)>,
    pub decoded: Option<unsafe extern "C" fn(Context, *const Decoded)>,
    pub presentation: Option<unsafe extern "C" fn(Context, *const Presentation)>,
    pub clock: Option<unsafe extern "C" fn(Context, *const Clock)>,
    pub message: Option<unsafe extern "C" fn(Context, u32, *const u8, usize)>,
    pub poll: Option<unsafe extern "C" fn(Context, u64, *mut Proposal, *mut u8, u32) -> i32>,
    pub result: Option<unsafe extern "C" fn(Context, u32, i32, *const u8, usize)>,
    pub gap: Option<unsafe extern "C" fn(Context, u64)>,
}
#[repr(C)]
struct Hooks {
    base: Table,
    callbacks: Callbacks,
}

#[repr(C)]
#[derive(Default, Copy, Clone)]
pub struct Counters {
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
pub struct Facts {
    pub prepare: Option<unsafe extern "C" fn(Context, *const u8, usize) -> i32>,
    pub counters: Option<unsafe extern "C" fn(Context, *const Counters)>,
}
#[repr(C)]
struct Extended {
    hooks: Hooks,
    facts: Facts,
}
#[derive(Clone, Copy)]
pub struct Loaded {
    pub cb: Callbacks,
    pub facts: Facts,
    pub extended: bool,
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
