//! Synthetic 4:2:0 pictures and IOSurface-backed pixel buffers holding them.
use super::ffi::*;
use std::{ffi::c_void, ptr};

/// Planar source of truth; chroma planes are half size.
pub struct Yuv {
    pub name: &'static str,
    pub w: usize,
    pub h: usize,
    pub y: Vec<u8>,
    pub cb: Vec<u8>,
    pub cr: Vec<u8>,
}

impl Yuv {
    fn build(name: &'static str, w: usize, h: usize,
             luma: impl Fn(usize, usize) -> u8,
             chroma: impl Fn(usize, usize) -> (u8, u8)) -> Self {
        assert!(w % 2 == 0 && h % 2 == 0);
        let (cw, ch) = (w / 2, h / 2);
        let mut y = Vec::with_capacity(w * h);
        for j in 0..h {
            y.extend((0..w).map(|i| luma(i, j)));
        }
        let (mut cb, mut cr) = (Vec::with_capacity(cw * ch), Vec::with_capacity(cw * ch));
        for j in 0..ch {
            for i in 0..cw {
                let (b, r) = chroma(i, j);
                cb.push(b);
                cr.push(r);
            }
        }
        Yuv { name, w, h, y, cb, cr }
    }
}

/// Eight 100 % and eight 75 % bars as BT.709 limited codes.
fn bars(w: usize, h: usize) -> Yuv {
    const FULL: [(u8, u8, u8); 8] = [
        (235, 128, 128), (219, 16, 138), (188, 154, 16), (173, 42, 26),
        (78, 214, 230), (63, 102, 240), (32, 240, 118), (16, 128, 128),
    ];
    const PART: [(u8, u8, u8); 8] = [
        (180, 128, 128), (168, 44, 136), (145, 147, 44), (133, 63, 52),
        (63, 193, 204), (51, 109, 212), (28, 212, 120), (16, 128, 128),
    ];
    let pick = move |x: usize, lower: bool| {
        let i = (x * 8 / w).min(7);
        if lower { PART[i] } else { FULL[i] }
    };
    Yuv::build("bars", w, h,
               |x, y| pick(x, y >= h / 2).0,
               |x, y| { let p = pick(x * 2, y * 2 >= h / 2); (p.1, p.2) })
}

/// Every luma code, horizontally, with neutral chroma.
fn luma_ramp(w: usize, h: usize) -> Yuv {
    Yuv::build("luma-ramp", w, h, |x, y| (x + y / 8) as u8, |_, _| (128, 128))
}

/// Every Cb code across and every Cr code down, at mid and varying luma.
fn chroma_ramp(w: usize, h: usize) -> Yuv {
    Yuv::build("chroma-ramp", w, h,
               |x, _| if x < w / 2 { 126 } else { 60 + (x % 140) as u8 },
               |x, y| (x as u8, y as u8))
}

/// All combinations of the edge codes of Y, Cb and Cr.
fn extrema(w: usize, h: usize) -> Yuv {
    const Y: [u8; 8] = [0, 1, 15, 16, 235, 236, 254, 255];
    const C: [u8; 7] = [0, 1, 16, 128, 240, 254, 255];
    // 49 chroma columns by 8 luma rows.
    Yuv::build("extrema", w, h,
               |_, y| Y[(y * 8 / h).min(7)],
               |x, _| {
                   let i = (x * 2 * 49 / w).min(48);
                   (C[i / 7], C[i % 7])
               })
}

/// Isolated chroma samples (Cb only, Cr only, both) and isolated luma samples.
/// Catches plane swaps, stride errors and half-sample siting errors.
fn impulses(w: usize, h: usize) -> Yuv {
    let (cw, ch) = (w / 2, h / 2);
    Yuv::build("uv-impulses", w, h,
               move |x, y| {
                   if x % 37 == 5 && y % 29 == 3 { 235 }
                   else if x == 0 || y == 0 || x == w - 1 || y == h - 1 { 180 }
                   else { 100 }
               },
               move |x, y| {
                   let corner = (x == 0 || x == cw - 1) && (y == 0 || y == ch - 1);
                   if corner { return (240, 240); }
                   match (x % 11, y % 7) {
                       (2, 2) => (240, 128),
                       (6, 2) => (128, 240),
                       (9, 5) => (16, 16),
                       _ => (128, 128),
                   }
               })
}

pub fn all(w: usize, h: usize) -> Vec<Yuv> {
    vec![bars(w, h), luma_ramp(w, h), chroma_ramp(w, h), extrema(w, h), impulses(w, h)]
}

/// All patterns tiled into one picture, for the scaled comparison.
pub fn mosaic(w: usize, h: usize) -> Yuv {
    let (tw, th) = (640, 360);
    let tiles = all(tw, th);
    let tile = |x: usize, y: usize| &tiles[(x / tw + 2 * (y / th)) % tiles.len()];
    Yuv::build("mosaic", w, h,
               |x, y| tile(x, y).y[(y % th) * tw + x % tw],
               |x, y| {
                   let t = tile(x * 2, y * 2);
                   let c = (y % (th / 2)) * (tw / 2) + x % (tw / 2);
                   (t.cb[c], t.cr[c])
               })
}

/// An owned CVPixelBuffer (+1).
pub struct Buffer(pub *mut c_void);

impl Buffer {
    pub fn empty(w: usize, h: usize, format: u32, surface: bool) -> Result<Buffer, String> {
        unsafe {
            let mut out = ptr::null_mut();
            let attributes = if surface {
                let nothing = CFDictionaryCreate(ptr::null(), ptr::null(), ptr::null(), 0,
                    &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
                let keys = [kCVPixelBufferIOSurfacePropertiesKey];
                let values = [nothing];
                let attributes = CFDictionaryCreate(ptr::null(), keys.as_ptr(), values.as_ptr(), 1,
                    &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
                CFRelease(nothing);
                attributes
            } else {
                ptr::null()
            };
            let status = CVPixelBufferCreate(ptr::null(), w, h, format, attributes, &mut out);
            if !attributes.is_null() {
                CFRelease(attributes);
            }
            if status != 0 || out.is_null() {
                return Err(format!("CVPixelBufferCreate({w}x{h}) failed: {status}"));
            }
            Ok(Buffer(out))
        }
    }

    /// A bi-planar '420v' or '420f' buffer holding `yuv`.
    pub fn new(yuv: &Yuv, full: bool, surface: bool) -> Result<Buffer, String> {
        let format = fourcc(if full { b"420f" } else { b"420v" });
        let buffer = Buffer::empty(yuv.w, yuv.h, format, surface)?;
        unsafe {
            if CVPixelBufferGetIOSurface(buffer.0).is_null() == surface {
                return Err(format!("IOSurface presence is not as requested ({surface})"));
            }
            if CVPixelBufferLockBaseAddress(buffer.0, 0) != 0 {
                return Err("CVPixelBufferLockBaseAddress failed".into());
            }
            let base = CVPixelBufferGetBaseAddressOfPlane(buffer.0, 0);
            let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer.0, 0);
            for row in 0..yuv.h {
                ptr::copy_nonoverlapping(yuv.y[row * yuv.w..].as_ptr(), base.add(row * stride), yuv.w);
            }
            let base = CVPixelBufferGetBaseAddressOfPlane(buffer.0, 1);
            let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer.0, 1);
            let cw = yuv.w / 2;
            for row in 0..yuv.h / 2 {
                for x in 0..cw {
                    *base.add(row * stride + 2 * x) = yuv.cb[row * cw + x];
                    *base.add(row * stride + 2 * x + 1) = yuv.cr[row * cw + x];
                }
            }
            CVPixelBufferUnlockBaseAddress(buffer.0, 0);
        }
        Ok(buffer)
    }

    pub fn retains(&self) -> isize {
        unsafe { CFGetRetainCount(self.0) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}
