// SPDX-License-Identifier: GPL-3.0-or-later
//! Peak restoration for the Linux NvVFX RGB10A2 TrueHDR runtime.
//! The curve and CUDA kernel follow Vibeshine Canary b8e976613424's
//! `truehdr_peak.h` and `truehdr_peak.cu`.

use std::ffi::c_void;
use std::ptr;

use libloading::Library;
use vibeshine_sdk::encoder::RtxHdrSettings;
use vibeshine_sdk::lifecycle::CleanupFailure;
use vibeshine_sdk::logging::Logger;

const LUT_LEN: usize = 1024;
const LUT_BYTES: usize = size_of::<[u32; LUT_LEN]>();
const NATIVE_PEAK: f64 = 1000.0;
const BLOCK_WIDTH: u32 = 32;
const BLOCK_HEIGHT: u32 = 8;
const PQ_M1: f64 = 2610.0 / 16384.0;
const PQ_M2: f64 = 2523.0 / 32.0;
const PQ_C1: f64 = 3424.0 / 4096.0;
const PQ_C2: f64 = 2413.0 / 128.0;
const PQ_C3: f64 = 2392.0 / 128.0;

type Handle = *mut c_void;
type Load = unsafe extern "C" fn(*mut Handle, *const c_void) -> i32;
type Release = unsafe extern "C" fn(Handle) -> i32;
type GetKernel = unsafe extern "C" fn(*mut Handle, Handle, *const std::ffi::c_char) -> i32;
type Alloc = unsafe extern "C" fn(*mut u64, usize) -> i32;
type AllocHost = unsafe extern "C" fn(*mut Handle, usize) -> i32;
type Free = unsafe extern "C" fn(u64) -> i32;
type Upload = unsafe extern "C" fn(u64, *const c_void, usize, Handle) -> i32;
type Launch = unsafe extern "C" fn(
    Handle,
    u32,
    u32,
    u32,
    u32,
    u32,
    u32,
    u32,
    Handle,
    *mut *mut c_void,
    *mut *mut c_void,
) -> i32;

/// The effect accepts higher settings, but its packed output saturates near
/// 1000 nits. Keep the native curve at that peak and restore luminance in CUDA.
pub(super) fn native_settings(mut settings: RtxHdrSettings) -> RtxHdrSettings {
    if f64::from(settings.peak_brightness) > NATIVE_PEAK {
        settings.middle_gray = (f64::from(settings.middle_gray) * NATIVE_PEAK
            / f64::from(settings.peak_brightness))
        .round()
        .clamp(10.0, 100.0) as i16;
        settings.peak_brightness = NATIVE_PEAK as i16;
    }
    settings
}

fn pq_to_nits(pq: f64) -> f64 {
    let p = pq.powf(PQ_M2.recip());
    10000.0 * ((p - PQ_C1).max(0.0) / (PQ_C2 - PQ_C3 * p)).powf(PQ_M1.recip())
}

fn nits_to_pq(nits: f64) -> f64 {
    let x = (nits / 10000.0).clamp(0.0, 1.0).powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * x) / (1.0 + PQ_C3 * x)).powf(PQ_M2)
}

fn table(settings: RtxHdrSettings) -> [u32; LUT_LEN] {
    let native_gray = f64::from(native_settings(settings).middle_gray);
    let requested_gray = f64::from(settings.middle_gray);
    let peak = f64::from(settings.peak_brightness);
    let scale = peak / NATIVE_PEAK;
    std::array::from_fn(|code| {
        let nits = pq_to_nits(code as f64 / 1023.0);
        let corrected = if requested_gray < 10.0 * scale {
            // Once the effect hits its 10-nit gray floor, uniform gain would
            // raise midtones beyond the setting. Anchor them at requested gray.
            if nits <= native_gray {
                nits * requested_gray / native_gray
            } else {
                requested_gray
                    + (nits - native_gray) * (peak - requested_gray) / (NATIVE_PEAK - native_gray)
            }
        } else {
            nits * scale
        };
        (nits_to_pq(corrected) * 1023.0).round().clamp(0.0, 1023.0) as u32
    })
}

/// All resources belong to the CUDA context current at construction. The owner
/// controls the context, effect stream and library lifetime through retirement.
pub(super) struct Peak {
    module: Handle,
    kernel: Handle,
    device_table: u64,
    pinned_table: Handle,
    unload: Release,
    free: Free,
    free_host: Release,
    upload: Upload,
    launch: Launch,
}

impl Peak {
    /// # Safety
    /// The caller holds the selected CUDA context current and must keep the
    /// installed CUDA driver library loaded until `retire` completes.
    pub(super) unsafe fn open(library: &Library, logger: &Logger) -> Result<Self, &'static str> {
        unsafe fn symbol<T: Copy>(library: &Library, name: &[u8]) -> Result<T, &'static str> {
            // SAFETY: Each caller supplies the exact ABI of its CUDA driver symbol.
            unsafe { library.get::<T>(name) }
                .map(|symbol| *symbol)
                .map_err(|_| "The CUDA driver lacks TrueHDR peak-correction commands")
        }
        // SAFETY: function names and signatures follow the public CUDA driver ABI.
        let (load, get, alloc, alloc_host): (Load, GetKernel, Alloc, AllocHost) = unsafe {
            (
                symbol(library, b"cuModuleLoadData\0")?,
                symbol(library, b"cuModuleGetFunction\0")?,
                symbol(library, b"cuMemAlloc_v2\0")?,
                symbol(library, b"cuMemAllocHost_v2\0")?,
            )
        };
        let mut peak = unsafe {
            Self {
                module: ptr::null_mut(),
                kernel: ptr::null_mut(),
                device_table: 0,
                pinned_table: ptr::null_mut(),
                unload: symbol(library, b"cuModuleUnload\0")?,
                free: symbol(library, b"cuMemFree_v2\0")?,
                free_host: symbol(library, b"cuMemFreeHost\0")?,
                upload: symbol(library, b"cuMemcpyHtoDAsync_v2\0")?,
                launch: symbol(library, b"cuLaunchKernel\0")?,
            }
        };
        const PTX: &str = concat!(include_str!("peak.ptx"), "\0");
        // SAFETY: all output pointers refer to caller-owned storage, PTX is
        // NUL-terminated and the owning CUDA context is current.
        let result = unsafe {
            if load(&mut peak.module, PTX.as_ptr().cast()) != 0 {
                Err("CUDA could not load the TrueHDR peak-correction kernel")
            } else if get(&mut peak.kernel, peak.module, c"pyrowave_map_peak".as_ptr()) != 0 {
                Err("CUDA could not resolve the TrueHDR peak-correction kernel")
            } else if alloc(&mut peak.device_table, LUT_BYTES) != 0 {
                Err("CUDA could not allocate the TrueHDR device lookup table")
            } else if alloc_host(&mut peak.pinned_table, LUT_BYTES) != 0 {
                Err("CUDA could not allocate the TrueHDR lookup-table upload buffer")
            } else {
                Ok(())
            }
        };
        if let Err(reason) = result {
            // SAFETY: the partial acquisition has issued no stream work.
            if let Err(cleanup) = unsafe { peak.retire() } {
                CleanupFailure::new(cleanup).warn(
                    logger,
                    "Could not fully release the TrueHDR lookup table",
                    "The provider continues without this peak-correction attempt.",
                );
            }
            return Err(reason);
        }
        Ok(peak)
    }

    /// # Safety
    /// The original context is current and its prior use of this table has
    /// completed. Upload and mapping must run on the same effect stream.
    pub(super) unsafe fn upload(
        &mut self,
        settings: RtxHdrSettings,
        stream: Handle,
    ) -> Result<(), &'static str> {
        settings
            .validate()
            .map_err(|_| "The TrueHDR peak settings are invalid")?;
        // SAFETY: the caller has drained previous access to the owned pinned
        // source. The allocation outlives the enqueued copy and its consumer.
        unsafe { ptr::write(self.pinned_table.cast::<[u32; LUT_LEN]>(), table(settings)) };
        if unsafe { (self.upload)(self.device_table, self.pinned_table, LUT_BYTES, stream) } != 0 {
            return Err("CUDA could not upload the TrueHDR peak lookup table");
        }
        Ok(())
    }

    /// # Safety
    /// `pixels` refers to a live RGB10A2 CUDA allocation on the current context
    /// with `height` writable rows of `pitch` bytes. The caller retains it and
    /// this table until the effect stream has completed the kernel.
    pub(super) unsafe fn apply(
        &self,
        mut pixels: u64,
        mut pitch: u32,
        mut width: u32,
        mut height: u32,
        stream: Handle,
    ) -> Result<(), &'static str> {
        if pixels == 0
            || pixels & 3 != 0
            || pitch & 3 != 0
            || width == 0
            || height == 0
            || width > pitch / 4
        {
            return Err("The TrueHDR RGB10A2 surface has an invalid layout");
        }
        let mut table = self.device_table;
        let mut args = [
            ptr::from_mut(&mut pixels).cast(),
            ptr::from_mut(&mut pitch).cast(),
            ptr::from_mut(&mut width).cast(),
            ptr::from_mut(&mut height).cast(),
            ptr::from_mut(&mut table).cast(),
        ];
        // SAFETY: argument layout matches the loaded entry point and the
        // driver copies argument values before returning from the launch.
        if unsafe {
            (self.launch)(
                self.kernel,
                width.div_ceil(BLOCK_WIDTH),
                height.div_ceil(BLOCK_HEIGHT),
                1,
                BLOCK_WIDTH,
                BLOCK_HEIGHT,
                1,
                0,
                stream,
                args.as_mut_ptr(),
                ptr::null_mut(),
            )
        } != 0
        {
            return Err("CUDA could not launch TrueHDR peak correction");
        }
        Ok(())
    }

    /// # Safety
    /// The original CUDA context is current and all commands that can reference
    /// these allocations or module have finished on that context.
    pub(super) unsafe fn retire(self) -> Result<(), &'static str> {
        // SAFETY: null handles denote partial setup. Every acquired resource
        // is released independently after the caller established completion.
        let host =
            !self.pinned_table.is_null() && unsafe { (self.free_host)(self.pinned_table) } != 0;
        let device = self.device_table != 0 && unsafe { (self.free)(self.device_table) } != 0;
        let module = !self.module.is_null() && unsafe { (self.unload)(self.module) } != 0;
        if host || device || module {
            return Err("CUDA could not release all TrueHDR peak-correction resources");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_peak_caps_and_rounds_middle_gray() {
        let settings = RtxHdrSettings {
            peak_brightness: 1800,
            middle_gray: 50,
            ..Default::default()
        };
        assert_eq!(native_settings(settings).peak_brightness, 1000);
        assert_eq!(native_settings(settings).middle_gray, 28);
        assert_eq!(
            native_settings(RtxHdrSettings::default()),
            RtxHdrSettings::default()
        );
    }

    #[test]
    fn lookup_restores_peak_and_remains_monotonic() {
        let peak_code = (nits_to_pq(1000.0) * 1023.0).round() as usize;
        for peak_brightness in [1100, 1500, 1800, 2000] {
            for middle_gray in [10, 11, 15, 20, 50, 100] {
                let settings = RtxHdrSettings {
                    peak_brightness,
                    middle_gray,
                    ..Default::default()
                };
                let lut = table(settings);
                assert_eq!((lut[0], lut[1023]), (0, 1023));
                assert!(lut.windows(2).all(|codes| codes[0] <= codes[1]));
                let mapped_peak = pq_to_nits(f64::from(lut[peak_code]) / 1023.0);
                assert!((mapped_peak - f64::from(peak_brightness)).abs() < 20.0);
            }
        }
    }

    #[test]
    fn lookup_preserves_gray_when_native_tuning_hits_its_floor() {
        let settings = RtxHdrSettings {
            peak_brightness: 2000,
            middle_gray: 10,
            ..Default::default()
        };
        let gray_code = (nits_to_pq(10.0) * 1023.0).round() as usize;
        let lut = table(settings);
        assert_eq!(native_settings(settings).middle_gray, 10);
        assert_eq!(lut[gray_code], gray_code as u32);
        let low_code = (nits_to_pq(5.0) * 1023.0).round() as usize;
        assert_eq!(lut[low_code], low_code as u32);
    }
}
