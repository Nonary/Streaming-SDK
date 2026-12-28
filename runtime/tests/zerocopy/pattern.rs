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

/// Side of the constant blocks the colour patterns are made of. Comparisons with
/// the reference skip the block edges, so chroma siting does not matter there.
pub const BLOCK: usize = 8;

/// True away from a block edge.
pub fn interior(x: usize, y: usize) -> bool {
    let inside = |p: usize| (2..BLOCK - 2).contains(&(p % BLOCK));
    inside(x) && inside(y)
}

impl Yuv {
    pub fn build(
        name: &'static str,
        w: usize,
        h: usize,
        luma: impl Fn(usize, usize) -> u8,
        chroma: impl Fn(usize, usize) -> (u8, u8),
    ) -> Self {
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
        Yuv {
            name,
            w,
            h,
            y,
            cb,
            cr,
        }
    }

    pub fn solid(w: usize, h: usize, (y, cb, cr): (u8, u8, u8)) -> Self {
        Yuv::build("solid", w, h, |_, _| y, |_, _| (cb, cr))
    }

    /// One (Y, Cb, Cr) per block, numbered row by row.
    fn blocks(
        name: &'static str,
        w: usize,
        h: usize,
        pick: impl Fn(usize) -> (u8, u8, u8),
    ) -> Self {
        let across = w.div_ceil(BLOCK);
        let at = move |x: usize, y: usize| pick(y / BLOCK * across + x / BLOCK);
        Yuv::build(
            name,
            w,
            h,
            |x, y| at(x, y).0,
            |x, y| {
                let p = at(x * 2, y * 2);
                (p.1, p.2)
            },
        )
    }
}

/// Every luma code with neutral chroma, a grid of chroma codes at three lumas,
/// and the edge codes of all three.
pub fn colours(w: usize, h: usize) -> Vec<Yuv> {
    const Y: [u8; 8] = [0, 1, 15, 16, 235, 236, 254, 255];
    const C: [u8; 7] = [0, 1, 16, 128, 240, 254, 255];
    let level = |i: usize| (i * 255 / 16) as u8;
    vec![
        Yuv::blocks("luma-ramp", w, h, |i| ((i % 256) as u8, 128, 128)),
        Yuv::blocks("chroma-grid", w, h, move |i| {
            let y = [60, 126, 200][(i / 289) % 3];
            (y, level(i % 17), level(i / 17 % 17))
        }),
        Yuv::blocks("extrema", w, h, |i| (Y[i / 49 % 8], C[i / 7 % 7], C[i % 7])),
        // 75 % and 100 % bars, as BT.709 limited codes.
        Yuv::blocks("bars", w, h, |i| {
            const BARS: [(u8, u8, u8); 16] = [
                (235, 128, 128),
                (219, 16, 138),
                (188, 154, 16),
                (173, 42, 26),
                (78, 214, 230),
                (63, 102, 240),
                (32, 240, 118),
                (16, 128, 128),
                (180, 128, 128),
                (168, 44, 136),
                (145, 147, 44),
                (133, 63, 52),
                (63, 193, 204),
                (51, 109, 212),
                (28, 212, 120),
                (16, 128, 128),
            ];
            BARS[i % 16]
        }),
    ]
}

fn dictionary(pairs: &[(CfRef, CfRef)]) -> CfRef {
    let (keys, values): (Vec<CfRef>, Vec<CfRef>) = pairs.iter().copied().unzip();
    unsafe {
        CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            keys.len() as isize,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }
}

fn number(value: i32) -> CfRef {
    // kCFNumberSInt32Type
    unsafe { CFNumberCreate(ptr::null(), 3, (&raw const value).cast()) }
}

/// An owned CVPixelBuffer (+1).
pub struct Buffer(pub *mut c_void);

impl Buffer {
    pub fn empty(w: usize, h: usize, format: u32, surface: bool) -> Result<Buffer, String> {
        unsafe {
            let mut out = ptr::null_mut();
            let attributes = if surface {
                let nothing = dictionary(&[]);
                let attributes = dictionary(&[(kCVPixelBufferIOSurfacePropertiesKey, nothing)]);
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

    /// Write `yuv` into a bi-planar buffer.
    pub fn fill(&self, yuv: &Yuv) -> Result<(), String> {
        unsafe {
            if CVPixelBufferLockBaseAddress(self.0, 0) != 0 {
                return Err("CVPixelBufferLockBaseAddress failed".into());
            }
            let base = CVPixelBufferGetBaseAddressOfPlane(self.0, 0);
            let stride = CVPixelBufferGetBytesPerRowOfPlane(self.0, 0);
            for row in 0..yuv.h {
                ptr::copy_nonoverlapping(
                    yuv.y[row * yuv.w..].as_ptr(),
                    base.add(row * stride),
                    yuv.w,
                );
            }
            let base = CVPixelBufferGetBaseAddressOfPlane(self.0, 1);
            let stride = CVPixelBufferGetBytesPerRowOfPlane(self.0, 1);
            let cw = yuv.w / 2;
            for row in 0..yuv.h / 2 {
                for x in 0..cw {
                    *base.add(row * stride + 2 * x) = yuv.cb[row * cw + x];
                    *base.add(row * stride + 2 * x + 1) = yuv.cr[row * cw + x];
                }
            }
            CVPixelBufferUnlockBaseAddress(self.0, 0);
        }
        Ok(())
    }

    /// A '420v' or '420f' buffer holding `yuv`.
    pub fn new(yuv: &Yuv, full: bool, surface: bool) -> Result<Buffer, String> {
        let format = fourcc(if full { b"420f" } else { b"420v" });
        let buffer = Buffer::empty(yuv.w, yuv.h, format, surface)?;
        if unsafe { CVPixelBufferGetIOSurface(buffer.0) }.is_null() == surface {
            return Err(format!(
                "IOSurface presence is not as requested ({surface})"
            ));
        }
        buffer.fill(yuv)?;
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

/// A pool that never holds more than `limit` buffers, as a decoder's does.
pub struct Pool {
    pool: *mut c_void,
    aux: CfRef,
}

impl Pool {
    pub fn new(w: usize, h: usize, limit: i32) -> Result<Pool, String> {
        unsafe {
            let nothing = dictionary(&[]);
            let values = [
                number(fourcc(b"420v") as i32),
                number(w as i32),
                number(h as i32),
                number(limit),
            ];
            let buffer = dictionary(&[
                (kCVPixelBufferPixelFormatTypeKey, values[0]),
                (kCVPixelBufferWidthKey, values[1]),
                (kCVPixelBufferHeightKey, values[2]),
                (kCVPixelBufferIOSurfacePropertiesKey, nothing),
            ]);
            let settings = dictionary(&[(kCVPixelBufferPoolMinimumBufferCountKey, values[3])]);
            let aux = dictionary(&[(kCVPixelBufferPoolAllocationThresholdKey, values[3])]);
            let mut pool = ptr::null_mut();
            let status = CVPixelBufferPoolCreate(ptr::null(), settings, buffer, &mut pool);
            for object in [nothing, buffer, settings].into_iter().chain(values) {
                CFRelease(object);
            }
            if status != 0 {
                return Err(format!("CVPixelBufferPoolCreate failed: {status}"));
            }
            Ok(Pool { pool, aux })
        }
    }

    /// None when every buffer is still held.
    pub fn try_get(&self) -> Result<Option<Buffer>, String> {
        let mut out = ptr::null_mut();
        let status = unsafe {
            CVPixelBufferPoolCreatePixelBufferWithAuxAttributes(
                ptr::null(),
                self.pool,
                self.aux,
                &mut out,
            )
        };
        match status {
            0 => Ok(Some(Buffer(out))),
            // kCVReturnWouldExceedAllocationThreshold
            -6689 => Ok(None),
            s => Err(format!("pool buffer: {s}")),
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        unsafe {
            CFRelease(self.aux);
            CFRelease(self.pool);
        }
    }
}
