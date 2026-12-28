//! Build a single presenter-owned video-repair/2 call. No pointer in a
//! provider request or output is supplied in the wire representation.
use super::*;
use std::{ffi::c_void, ptr};
use streaming_plugins::native::Context;

const VULKAN_FSR: u32 = 8;
const DEADLINE_SWAP: u32 = 16;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    id: u64,
    epoch: u32,
    now_us: u64,
    #[serde(default)]
    previous_target_us: u64,
    #[serde(default)]
    decoded_us: u64,
    #[serde(default)]
    refresh_us: u32,
    #[serde(default)]
    overlap_us: u64,
    #[cfg(not(windows))]
    #[serde(default)]
    adaptive: bool,
    #[cfg(not(windows))]
    #[serde(default)]
    predict: bool,
    #[cfg(not(windows))]
    #[serde(default)]
    gpu_decode_us: u64,
    #[cfg(not(windows))]
    #[serde(default)]
    gpu_draw_us: u64,
    #[cfg(not(windows))]
    #[serde(default)]
    handoff_us: u64,
    #[cfg(not(windows))]
    #[serde(default)]
    observe_only: bool,
    #[cfg(windows)]
    context: String,
    #[cfg(windows)]
    back: String,
    #[cfg(windows)]
    target: String,
    #[cfg(windows)]
    scheduled: bool,
}

// Layouts from client/include/repair_provider.h. The schedule begins with
// the v1 prefix and has room for the negotiated Vulkan fraction.
#[repr(C)]
#[derive(Default)]
struct Schedule {
    decoded_us: u64,
    refresh_us: u32,
    source_period_us: u32,
    target_us: u64,
    fraction: f32,
}
#[repr(C)]
struct Frame {
    size: u32,
    epoch: u32,
    id: u64,
    frame: *const FrameMeta,
    next: *const FrameMeta,
    yuv: *const u8,
    next_yuv: *const u8,
    context: Context,
    back: Context,
    target: Context,
    user: *mut c_void,
    draw_next: Option<unsafe extern "C" fn(Context, Context) -> i32>,
    previous_target_us: u64,
    now_us: u64,
    schedule: *mut Schedule,
}
#[cfg(windows)]
#[repr(C)]
struct RequestFrame {
    base: Frame,
    overlap_us: u64,
}
#[cfg(not(windows))]
#[repr(C)]
struct Wayland {
    base: Frame,
    adaptive: u32,
}

#[repr(C)]
#[derive(Default, Serialize)]
struct Stall {
    wait_us: u32,
    fraction: f32,
}

#[cfg(not(windows))]
#[repr(C)]
struct Gpu {
    wayland: Wayland,
    stall: *mut Stall,
    overlap_us: u64,
    gpu_decode_us: u64,
    gpu_draw_us: u64,
    handoff_us: u64,
    earliest_us: *mut u64,
}
#[cfg(not(windows))]
#[repr(C)]
struct RequestFrame {
    base: Gpu,
    observe_only: u32,
}

impl Media {
    pub(super) fn repair(
        &mut self,
        method: &str,
        input: &[u8],
        _peer: Option<&Peer>,
    ) -> Result<Vec<u8>> {
        if self.slot != Slot::VideoRepair {
            return Err(Error::unsupported());
        }
        let index = self
            .session
            .claim("video-repair", 0)
            .ok_or_else(|| Error::failed("missing repair provider"))?;
        let (table, context) = self
            .session
            .get(index)
            .ok_or_else(|| Error::failed("repair provider disabled"))?;
        let vulkan = self.flags & VULKAN_FSR != 0;
        match method {
            "media.repair.capabilities" => {
                if !input.is_empty() {
                    return Err(Error::invalid("expected empty repair capability query"));
                }
                // SAFETY: Session::get returns the validated provider's table
                // and this session remains borrowed until we copy the mask.
                let flags = unsafe { (*table).capabilities };
                return json(obj!({
                    "vulkan_fsr": flags & VULKAN_FSR != 0,
                    "deadline_swap": flags & DEADLINE_SWAP != 0,
                    "backend": if vulkan { "vulkan" } else if cfg!(windows) { "d3d11" } else { "sdl" }
                }));
            }
            "media.repair.plan" => {}
            _ => return Err(Error::unsupported()),
        }
        let plan: Plan = parse(input)?;
        if self.meta.generated() {
            return Err(Error::invalid(
                "frame repair requires original frame metadata",
            ));
        }
        let repair = self
            .session
            .extensions(index)
            .and_then(|ext| ext.repair)
            .ok_or_else(Error::unsupported)?;
        let mut schedule = Schedule {
            decoded_us: plan.decoded_us,
            refresh_us: plan.refresh_us,
            ..Default::default()
        };
        let base = Frame {
            size: size_of::<RequestFrame>() as u32,
            epoch: plan.epoch,
            id: plan.id,
            frame: &self.meta,
            next: ptr::null(),
            yuv: ptr::null(),
            next_yuv: ptr::null(),
            context: ptr::null_mut(),
            back: ptr::null_mut(),
            target: ptr::null_mut(),
            user: ptr::null_mut(),
            draw_next: None,
            previous_target_us: plan.previous_target_us,
            now_us: plan.now_us,
            schedule: &mut schedule,
        };
        #[cfg(windows)]
        let (context_pin, back_pin, target_pin) = (
            device::opaque(&plan.context, "repair.d3d11.context")?,
            device::opaque(&plan.back, "repair.d3d11.back")?,
            device::opaque(&plan.target, "repair.d3d11.target")?,
        );
        #[cfg(windows)]
        let request = {
            if vulkan {
                return Err(Error::unsupported());
            }
            let mut base = base;
            base.context = device::pointer(&context_pin);
            base.back = device::pointer(&back_pin);
            base.target = device::pointer(&target_pin);
            if !plan.scheduled {
                base.schedule = ptr::null_mut();
            }
            RequestFrame {
                base,
                overlap_us: plan.overlap_us,
            }
        };
        #[cfg(windows)]
        let (stall, earliest) = (Stall::default(), 0u64);
        #[cfg(not(windows))]
        let (mut stall, mut earliest) = (Stall::default(), 0u64);
        #[cfg(not(windows))]
        let request = {
            if !vulkan && (plan.predict || plan.observe_only) {
                return Err(Error::invalid(
                    "prediction and observation require Vulkan repair",
                ));
            }
            RequestFrame {
                base: Gpu {
                    wayland: Wayland {
                        base,
                        adaptive: plan.adaptive.into(),
                    },
                    stall: if plan.predict {
                        &mut stall
                    } else {
                        ptr::null_mut()
                    },
                    overlap_us: plan.overlap_us,
                    gpu_decode_us: plan.gpu_decode_us,
                    gpu_draw_us: plan.gpu_draw_us,
                    handoff_us: plan.handoff_us,
                    earliest_us: &mut earliest,
                },
                observe_only: plan.observe_only.into(),
            }
        };
        let mut rtp = 0;
        // SAFETY: Session validated this role and pinned its code at open.
        // The presenter lends all inputs, optional device pins and writable
        // outputs only through this synchronous presenter-thread callback.
        let code = unsafe { repair(context, ptr::from_ref(&request).cast(), &mut rtp) };
        if !(0..=1).contains(&code)
            || (vulkan && code == 1 && !schedule.fraction.is_finite())
            || (stall.wait_us != 0 && !(stall.fraction > 1.0 && stall.fraction <= 1.75))
        {
            let covered = self.session.disable(index).map_err(Error::failed)?;
            return Err(Error::failed(if covered {
                "repair failed, provider disabled"
            } else {
                "repair failed, no fallback provider"
            }));
        }
        json(obj!({
            "reconstructed": code == 1, "rtp": rtp,
            "target_us": schedule.target_us, "source_period_us": schedule.source_period_us,
            "fraction": if vulkan && code == 1 { schedule.fraction } else { 0.0 },
            "earliest_us": earliest, "stall": (stall.wait_us != 0).then_some(stall)
        }))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
