//! Synchronous, thread-owned XCB connection. No Xlib global error handlers.
#![allow(unsafe_code)]
use std::{
    ffi::{CString, c_char, c_void},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    ptr::NonNull,
};
use streaming_host_sdk::stream::dmabuf::{DmaBufFrame, DmaBufPlane, FrameColor};

unsafe extern "C" {
    fn seat_open(w: u32, h: u32, node: *const c_char) -> *mut c_void;
    fn seat_close(display: *mut c_void);
    fn seat_event(display: *mut c_void, kind: u8, detail: u8, x: i16, y: i16) -> i32;
    fn seat_window(d: *mut c_void, pid: u32) -> i32;
    fn seat_position(display: *mut c_void) -> i32;
    fn seat_read(
        display: *mut c_void,
        fd: i32,
        fence: i32,
        pitch: u32,
        offset: u32,
        modifier: u64,
        format: u32,
        dst: *mut u8,
    ) -> i32;
    fn seat_frame(
        display: *mut c_void,
        pixels: *const u8,
        pitch: *mut u32,
        modifier: *mut u64,
        fence: *mut i32,
    ) -> i32;
}

pub(super) struct Display(NonNull<c_void>, u32, u32);
impl Display {
    pub fn open(w: u32, h: u32, node: Option<&str>) -> Option<Self> {
        if !(640..=7680).contains(&w) || !(480..=4320).contains(&h) {
            return None;
        }
        let name = node.map(CString::new).transpose().ok()?;
        // SAFETY: seat_open borrows the optional node only during this call.
        let ptr =
            unsafe { seat_open(w, h, name.as_ref().map_or(std::ptr::null(), |s| s.as_ptr())) };
        Some(Self(NonNull::new(ptr)?, w, h))
    }
    pub fn event(&mut self, kind: u8, detail: u8, x: i16, y: i16) -> bool {
        // SAFETY: self exclusively owns the live connection.
        unsafe { seat_event(self.0.as_ptr(), kind, detail, x, y) != 0 }
    }
    pub fn visible(&mut self, pid: u32) -> bool {
        // SAFETY: the connection stays alive for this synchronous query.
        unsafe { seat_window(self.0.as_ptr(), pid) != 0 }
    }
    pub fn position(&mut self) -> i32 {
        // SAFETY: self exclusively owns the live connection.
        unsafe { seat_position(self.0.as_ptr()) }
    }
    pub fn read_pixels(&mut self, frame: &DmaBufFrame) -> Option<Vec<u8>> {
        let [plane] = frame.planes.as_slice() else {
            return None;
        };
        if (frame.width, frame.height) != (self.1, self.2) {
            return None;
        }
        let mut data = vec![0u8; (self.1 * self.2 * 4) as usize];
        // SAFETY: the frame keeps the two descriptors alive and data has
        // exactly the validated display dimensions for the duration of the copy.
        if unsafe {
            seat_read(
                self.0.as_ptr(),
                plane.dma_buf.as_raw_fd(),
                plane.acquire_fence.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                plane.pitch,
                plane.offset,
                frame.modifier,
                frame.fourcc,
                data.as_mut_ptr(),
            )
        } == 0
        {
            return None;
        }
        Some(data)
    }
    pub fn calibrated_pixels(&mut self, frame: &DmaBufFrame) -> Option<Vec<u8>> {
        if (frame.width, frame.height) != (self.1, self.2)
            || frame.color != FrameColor::Srgb
            || ![
                u32::from_le_bytes(*b"XR24"),
                u32::from_le_bytes(*b"AR24"),
                u32::from_le_bytes(*b"XB24"),
                u32::from_le_bytes(*b"AB24"),
            ]
            .contains(&frame.fourcc)
        {
            return None;
        }
        let mut data = self.read_pixels(frame)?;
        if let Some(lut) = &frame.gamma_lut {
            apply_gamma(&mut data, lut);
        }
        Some(data)
    }
    pub fn upload(&mut self, sequence: u64, timestamp_ns: u64, data: &[u8]) -> Option<DmaBufFrame> {
        if data.len() != (self.1 * self.2 * 4) as usize {
            return None;
        }
        let pixels = data.as_ptr();
        let (mut pitch, mut modifier, mut fence) = (0, 0, -1);
        // SAFETY: all three output slots are live, independent and writable.
        let fd = unsafe {
            seat_frame(
                self.0.as_ptr(),
                pixels,
                &mut pitch,
                &mut modifier,
                &mut fence,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: success transfers both freshly exported descriptors.
        let (dma_buf, fence) = unsafe { (OwnedFd::from_raw_fd(fd), OwnedFd::from_raw_fd(fence)) };
        Some(DmaBufFrame {
            sequence,
            timestamp_ns,
            width: self.1,
            height: self.2,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier,
            color: FrameColor::Srgb,
            gamma_lut: None,
            planes: vec![DmaBufPlane {
                dma_buf,
                pitch,
                offset: 0,
                acquire_fence: Some(fence),
            }],
        })
    }
}
// The local wire carries calibrated XRGB8888. Bake the CRTC calibration
// into the disposable copy once, before the viewer draws its own UI.
fn apply_gamma(pixels: &mut [u8], lut: &streaming_host_sdk::stream::dmabuf::GammaLut) {
    let table: [[u8; 3]; 256] = std::array::from_fn(|i| {
        lut.sample([i as u16 * 257; 3])
            .map(|v| ((u32::from(v) + 128) / 257) as u8)
    });
    for [b, g, r, _] in pixels.as_chunks_mut::<4>().0 {
        *r = table[*r as usize][0];
        *g = table[*g as usize][1];
        *b = table[*b as usize][2];
    }
}

#[test]
fn calibration_preserves_x_and_maps_bgr_independently() {
    use streaming_host_sdk::stream::dmabuf::{GammaLut, GammaLutSource};
    let lut = GammaLut::new(
        GammaLutSource {
            drm_card: 0,
            crtc_id: 1,
            blob_id: 2,
        },
        vec![[65535, 0, 0], [0, 65535, 0]],
    )
    .unwrap();
    let mut pixels = [200, 127, 0, 7, 15, 80, 255, 9];
    apply_gamma(&mut pixels, &lut);
    assert_eq!(pixels, [0, 127, 255, 7, 0, 80, 0, 9]);
}
impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: this is the unique owner returned by seat_open.
        unsafe { seat_close(self.0.as_ptr()) }
    }
}

pub fn channel() -> bool {
    unsafe extern "C" {
        fn seat_channel() -> i32;
    }
    // SAFETY: queries only the kernel credentials of standard input.
    unsafe { seat_channel() != 0 }
}

#[cfg(seat_fuse)]
pub(super) fn serve(
    path: &std::path::Path,
    life: &std::os::unix::net::UnixStream,
    count: u8,
) -> bool {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn pad_serve(path: *const c_char, fd: i32, count: i32) -> i32;
    }
    let Ok(path) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: the mount point and borrowed socket live until the loop returns.
    unsafe { pad_serve(path.as_ptr(), life.as_raw_fd(), i32::from(count)) == 0 }
}

#[cfg(seat_fuse)]
pub(super) fn pad_probe(file: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn seat_pad_probe(fd: i32) -> i32;
    }
    // SAFETY: this self-check borrows the caller's private evdev file for
    // synchronous ioctls and one rumble write. It never closes the fd.
    unsafe { seat_pad_probe(file.as_raw_fd()) == 1 }
}
