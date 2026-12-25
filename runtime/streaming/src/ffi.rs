//! C callers lend live buffers for the stated sizes, never alias the receiver,
//! and serialize all access. See include/stream_compat.h.
use crate::{
    controller, foundation,
    offer::{Framing, Request},
    video::{Frame, MAX_BYTES, MAX_PACKETS, Packet, Receiver},
};
use std::ffi::c_void;

#[repr(C)]
pub struct FrameView {
    pub version: u32,
    pub size: u32,
    pub sequence: u32,
    pub rtp: u32,
    pub flags: u32,
    pub critical: u32,
    pub source_us: u64,
    pub receive_us: u64,
    pub reassembled_us: u64,
    pub capture_host_us: u64,
    pub data: *const u8,
    pub bytes: usize,
    pub packets: *const Packet,
    pub count: usize,
}
impl FrameView {
    /// # Safety
    /// The caller guarantees readable, aligned slices for nonempty fields.
    pub unsafe fn copy(&self) -> Option<Frame> {
        if self.version != 1
            || (self.size as usize) < size_of::<Self>()
            || self.flags & !3 != 0
            || self.bytes == 0
            || self.bytes > MAX_BYTES
            || self.count > MAX_PACKETS
            || self.data.is_null()
            || self.count != 0 && (self.packets.is_null() || !self.packets.is_aligned())
        {
            return None;
        }
        let frame = Frame {
            sequence: self.sequence,
            rtp: self.rtp,
            receive_us: self.receive_us,
            reassembled_us: self.reassembled_us,
            capture_host_us: self.capture_host_us,
            processing: 0,
            independent: self.flags & 1 != 0,
            critical: self.critical,
            data: unsafe { std::slice::from_raw_parts(self.data, self.bytes) }.to_vec(),
            packets: if self.count == 0 {
                vec![]
            } else {
                unsafe { std::slice::from_raw_parts(self.packets, self.count) }.to_vec()
            },
        };
        frame.valid_map().then_some(frame)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn vs_pyrowave_announce(
    codecs: u32,
    flags: u32,
    link: u32,
    pace: u32,
    sdp: *const u8,
    len: usize,
    out: *mut u8,
    cap: usize,
) -> u32 {
    if out.is_null() || cap == 0 {
        return 0;
    }
    unsafe {
        out.write(0);
    }
    if flags & !31 != 0 || sdp.is_null() || len > 65536 {
        return 0;
    }
    let Ok(text) = std::str::from_utf8(unsafe { std::slice::from_raw_parts(sdp, len) }) else {
        return 0;
    };
    let req = Request {
        codecs,
        ten: flags & 1 != 0,
        full: flags & 2 != 0,
        hdr: flags & 4 != 0,
        legacy: flags & 8 != 0,
        compression: flags & 16 != 0,
        link,
        pace,
    };
    let Ok((a, body)) = req.announce(text) else {
        return 0;
    };
    if body.len() >= cap {
        return 0;
    }
    unsafe {
        out.copy_from_nonoverlapping(body.as_ptr(), body.len());
        out.add(body.len()).write(0);
    }
    a.framing as u32
}
pub enum Video {
    Nv(Receiver),
    Pyrf(foundation::Receiver),
    Helios(crate::helios::Receiver),
}
impl Video {
    pub fn new(f: Option<Framing>, size: usize, capture: bool) -> Option<Self> {
        if !(256..=1392).contains(&size) {
            return None;
        }
        Some(if f == Some(Framing::Foundation) {
            Self::Pyrf(Default::default())
        } else if f == Some(Framing::Helios) {
            Self::Helios(Default::default())
        } else {
            Self::Nv(Receiver::new(f, size, capture, Some(crate::fec::repair))?)
        })
    }
    pub fn push(
        &mut self,
        p: &[u8],
        now: u64,
        deadline: Option<u64>,
        start: impl FnMut(u32, u32),
        mut frame: impl FnMut(Frame),
    ) {
        match self {
            Self::Nv(rx) if p.is_empty() => {
                if let Some(f) = rx.expire(now) {
                    frame(f);
                }
            }
            Self::Nv(rx) => rx.push(p, now, deadline, start, frame),
            Self::Helios(rx) => {
                if let Some(f) = rx.push(p, now, start) {
                    frame(f);
                }
            }
            Self::Pyrf(rx) => {
                if let Some(f) = rx.push(p, now, start) {
                    frame(f);
                }
            }
        }
    }
}
struct CReceiver {
    video: Video,
    last: Option<u32>,
    ticks: u64,
}
#[unsafe(no_mangle)]
extern "C" fn vs_receiver_create(kind: u32, size: usize, timing: i32) -> *mut CReceiver {
    let f = match kind {
        1 => Some(Framing::Records),
        2 => Some(Framing::LengthPrefixed),
        3 => Some(Framing::Complete),
        4 => Some(Framing::Foundation),
        5 => None,
        6 => Some(Framing::Helios),
        _ => return std::ptr::null_mut(),
    };
    Video::new(f, size, timing != 0).map_or(std::ptr::null_mut(), |video| {
        Box::into_raw(Box::new(CReceiver {
            video,
            last: None,
            ticks: 0,
        }))
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn vs_receiver_destroy(r: *mut CReceiver) {
    if !r.is_null() {
        drop(unsafe { Box::from_raw(r) });
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn vs_receiver_push(
    r: *mut CReceiver,
    data: *const u8,
    len: usize,
    now: u64,
    deadline: u64,
    cb: Option<unsafe extern "C" fn(*mut c_void, *const FrameView)>,
    ctx: *mut c_void,
) -> i32 {
    let (Some(r), Some(cb)) = (unsafe { r.as_mut() }, cb) else {
        return -1;
    };
    if len > 1408 || data.is_null() && len != 0 {
        return -1;
    }
    let p = if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data, len) }
    };
    let mut n = 0;
    r.video.push(
        p,
        now,
        (deadline != 0).then_some(deadline),
        |_, _| {},
        |f| {
            if let Some(last) = r.last.replace(f.rtp) {
                r.ticks = r.ticks.saturating_add(u64::from(f.rtp.wrapping_sub(last)));
            }
            let view = FrameView {
                version: 1,
                size: size_of::<FrameView>() as u32,
                sequence: f.sequence,
                rtp: f.rtp,
                flags: f.independent.into(),
                critical: f.critical,
                source_us: r.ticks.saturating_mul(100) / 9,
                receive_us: f.receive_us,
                reassembled_us: f.reassembled_us,
                capture_host_us: f.capture_host_us,
                data: f.data.as_ptr(),
                bytes: f.data.len(),
                packets: f.packets.as_ptr(),
                count: f.packets.len(),
            };
            unsafe {
                cb(ctx, &view);
            }
            n += 1;
        },
    );
    n
}
#[unsafe(no_mangle)]
unsafe extern "C" fn vs_controller_feedback(kind: u16, data: *const u8, len: usize) -> i32 {
    if data.is_null() || len > 1024 {
        return -1;
    }
    controller::feedback(kind, unsafe { std::slice::from_raw_parts(data, len) })
        .map_or(-1, i32::from)
}
unsafe fn copy(p: Option<Vec<u8>>, out: *mut u8, cap: usize) -> usize {
    if let Some(p) = p
        && !out.is_null()
        && p.len() <= cap
    {
        unsafe {
            out.copy_from_nonoverlapping(p.as_ptr(), p.len());
        }
        p.len()
    } else {
        0
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn vs_controller_binding(id: i32, owner: u64, out: *mut u8, cap: usize) -> usize {
    unsafe { copy(controller::binding(id, owner), out, cap) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn vs_controller_attributes(
    id: i32,
    descriptor: *const u8,
    len: usize,
    out: *mut u8,
    cap: usize,
) -> usize {
    if descriptor.is_null() || len != 76 {
        return 0;
    }
    let bytes = unsafe { std::slice::from_raw_parts(descriptor, len) };
    unsafe { copy(controller::attributes(id, bytes), out, cap) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn vs_controller_status(id: i32, flags: u8, out: *mut u8, cap: usize) -> usize {
    unsafe { copy(controller::status(id, flags), out, cap) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn vs_controller_opus(
    id: i32,
    seq: u32,
    samples: u16,
    opus: *const u8,
    len: usize,
    out: *mut u8,
    cap: usize,
) -> usize {
    if opus.is_null() || len > 512 {
        return 0;
    }
    unsafe {
        copy(
            controller::microphone(id, seq, samples, std::slice::from_raw_parts(opus, len)),
            out,
            cap,
        )
    }
}
