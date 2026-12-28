//! Optional owner-thread compositor using the SDK's plugin_draw.c adapter.
use super::*;
use std::{ffi::c_void, ptr::NonNull};
// The original adapter calls m7_plugins_* with our Manager as its opaque owner.
use provider_c as _;

#[repr(C)]
struct Viewport {
    source: [f32; 4],
    destination: [f32; 4],
}
unsafe extern "C" {
    fn m7_draw_open(manager: *mut c_void, info: *const Open, renderer: *mut c_void) -> *mut c_void;
    fn m7_draw_open_for(
        manager: *mut c_void,
        info: *const Open,
        renderer: *mut c_void,
        owner: *mut c_void,
    ) -> *mut c_void;
    fn m7_draw_close(draw: *mut c_void);
    fn m7_draw_count(draw: *const c_void) -> u32;
    fn m7_draw_viewport(draw: *const c_void) -> Viewport;
    fn m7_draw_reset(draw: *mut c_void);
    fn m7_draw_redraw(draw: *mut c_void, now_us: u64) -> i32;
    #[cfg(not(windows))]
    fn m7_draw_sdl(
        draw: *mut c_void,
        meta: *const FrameMeta,
        id: u64,
        now_us: u64,
        target_us: u64,
    ) -> i32;
    #[cfg(windows)]
    fn streaming_draw_d3d11(
        draw: *mut c_void,
        back: *mut c_void,
        frame: *const c_void,
        len: usize,
    ) -> i32;
}

pub(super) struct Compositor {
    raw: NonNull<c_void>,
    _renderer: Option<Resource>,
    _owner: device::Pins,
}
impl Drop for Compositor {
    fn drop(&mut self) {
        // SAFETY: all native objects and their contexts are pinned through this close.
        unsafe { m7_draw_close(self.raw.as_ptr()) };
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    video: media::Request,
    renderer: Option<String>,
}
impl Native {
    pub(super) fn compositor_call(&mut self, method: &str, input: &[u8]) -> Result<Vec<u8>> {
        match method {
            #[cfg(not(windows))]
            "draw.d3d11" => return Err(Error::unsupported()),
            #[cfg(windows)]
            "draw.sdl" => return Err(Error::unsupported()),
            "draw.open" => {
                if self.compositor.is_some() {
                    return Err(Error::invalid("close the previous compositor first"));
                }
                let Request { video, renderer } = parse(input)?;
                if video.device.is_some() {
                    return Err(Error::invalid(
                        "the compositor selects its own graphics device",
                    ));
                }
                let (slot, mut args, pins, _) = video.prepare()?;
                if slot != Slot::VideoDraw {
                    return Err(Error::invalid("expected video-draw/2"));
                }
                let kind = if cfg!(windows) {
                    "draw.d3d11.device"
                } else {
                    "draw.sdl.renderer"
                };
                let renderer = renderer
                    .as_deref()
                    .map(|name| device::opaque(name, kind))
                    .transpose()?;
                let address = renderer
                    .as_ref()
                    .map_or(std::ptr::null_mut(), device::pointer);
                // The stage opens both contracts when a draw provider is selected.
                self.authorize("video-draw/2")?;
                self.authorize("video-source/2")?;
                args.base.size = size_of::<Open>() as u32;
                let manager = std::ptr::from_mut(&mut self.manager).cast::<c_void>();
                // SAFETY: plugins/capi borrows exactly streaming_plugins::Manager here.
                // The SDK adapter owns both sessions. They share registration pins
                // and the caller keeps the current renderer valid until close.
                let raw = unsafe {
                    if pins.owner().is_null() {
                        m7_draw_open(manager, &args.base, address)
                    } else {
                        m7_draw_open_for(manager, &args.base, address, pins.owner())
                    }
                };
                let raw = NonNull::new(raw)
                    .ok_or_else(|| Error::failed("cannot open native compositor"))?;
                self.compositor = Some(Compositor {
                    raw,
                    _renderer: renderer,
                    _owner: pins,
                });
                return json(());
            }
            "draw.close" => {
                self.compositor = None;
                return json(());
            }
            _ => (),
        }
        let draw = self
            .compositor
            .as_mut()
            .ok_or_else(|| Error::invalid("open a compositor first"))?
            .raw
            .as_ptr();
        // SAFETY: all operations run on the endpoint's creating thread. The renderer,
        // device and regular native sessions remain live across all stage calls.
        match method {
            "draw.count" => json(unsafe { m7_draw_count(draw) }),
            "draw.reset" => {
                unsafe { m7_draw_reset(draw) };
                json(())
            }
            "draw.viewport" => {
                let v = unsafe { m7_draw_viewport(draw) };
                json([v.source, v.destination])
            }
            "draw.redraw" => match unsafe { m7_draw_redraw(draw, parse(input)?) } {
                0 => json(false),
                1 => json(true),
                _ => Err(Error::failed("redraw check failed")),
            },
            #[cfg(not(windows))]
            "draw.sdl" => {
                let (meta, id, now, target): (Meta, u64, u64, u64) = parse(input)?;
                if unsafe { m7_draw_sdl(draw, &meta.into(), id, now, target) } != 0 {
                    return Err(Error::failed("SDL composition failed"));
                }
                json(())
            }
            #[cfg(windows)]
            "draw.d3d11" => {
                let (back, frame): (String, String) = parse(input)?;
                let back = device::opaque(&back, "draw.d3d11.texture")?;
                let frame = resource(&frame, "draw.d3d11.frame")?;
                // SAFETY: registered ID3D11Texture2D and M7DrawFrameV1 with valid
                // context, targets and nested pointers remain pinned until return.
                if unsafe {
                    streaming_draw_d3d11(
                        draw,
                        device::pointer(&back),
                        device::pointer(&frame),
                        frame.len(),
                    )
                } != 0
                {
                    return Err(Error::failed("D3D11 composition failed"));
                }
                json(())
            }
            _ => Err(Error::unsupported()),
        }
    }
}
