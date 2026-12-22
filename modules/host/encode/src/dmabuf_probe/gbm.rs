use std::ffi::c_void;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::Path;
use std::ptr;

use vibeshine_sdk::encoder::{BitDepth, EncoderResult};

use crate::gbm_device::GbmDevice;

use super::{Surface, inconclusive};

type Handle = *mut c_void;

#[cfg(target_os = "linux")]
const GBM_BO_USE_SCANOUT: u32 = 1 << 0;
#[cfg(target_os = "freebsd")]
const GBM_BO_USE_RENDERING: u32 = 1 << 2;
const GBM_BO_USE_LINEAR: u32 = 1 << 4;
const GBM_BO_TRANSFER_WRITE: u32 = 1 << 1;

struct Buffer<'a> {
    _device: &'a GbmDevice,
    handle: Handle,
    destroy: unsafe extern "C" fn(Handle),
}

impl Drop for Buffer<'_> {
    fn drop(&mut self) {
        // SAFETY: The buffer owns this handle and its device outlives it.
        unsafe { (self.destroy)(self.handle) };
    }
}

struct Mapping<'a> {
    buffer: &'a Buffer<'a>,
    data: Handle,
    unmap: unsafe extern "C" fn(Handle, Handle),
}

impl Drop for Mapping<'_> {
    fn drop(&mut self) {
        // SAFETY: This mapping owns the token returned for this live buffer.
        unsafe { (self.unmap)(self.buffer.handle, self.data) };
    }
}

pub(super) fn allocate(
    render_node: &Path,
    width: u32,
    height: u32,
    depth: BitDepth,
    pixel_for_row: impl Fn(u32) -> u32,
) -> EncoderResult<Surface> {
    let row_bytes = width
        .checked_mul(4)
        .filter(|&size| size != 0 && height != 0)
        .ok_or_else(|| inconclusive("The offscreen GBM probe dimensions are invalid"))?;
    let minor = render_node
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("renderD"))
        .filter(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|digits| digits.parse::<u32>().ok());
    if render_node.parent() != Some(Path::new("/dev/dri")) || minor.is_none_or(|minor| minor < 128)
    {
        return Err(inconclusive(
            "The offscreen GBM probe requires a DRM render node",
        ));
    }
    if std::env::var_os("VIBESHINE_RENDER_NODE")
        .is_some_and(|grant| grant != render_node.as_os_str())
    {
        return Err(inconclusive(
            "The offscreen GBM probe requires the selected DRM render node",
        ));
    }
    let formats: &[[u8; 4]] = match depth {
        BitDepth::Eight => &[*b"XR24"],
        BitDepth::Ten => &[*b"XR30", *b"AR30"],
    };
    let device = GbmDevice::open(render_node).map_err(|error| inconclusive(error.reason()))?;
    macro_rules! symbol {
        ($symbol:literal, $signature:ty) => {
            // SAFETY: The private GBM library exports this public ABI signature.
            *unsafe {
                device
                    ._library
                    .get::<$signature>(concat!($symbol, "\0").as_bytes())
            }
            .map_err(|_| inconclusive(concat!("GBM lacks ", $symbol, " for the offscreen probe")))?
        };
    }
    let create = symbol!(
        "gbm_bo_create",
        unsafe extern "C" fn(Handle, u32, u32, u32, u32) -> Handle
    );
    let destroy = symbol!("gbm_bo_destroy", unsafe extern "C" fn(Handle));
    let map = symbol!(
        "gbm_bo_map",
        unsafe extern "C" fn(Handle, u32, u32, u32, u32, u32, *mut u32, *mut Handle) -> Handle
    );
    let unmap = symbol!("gbm_bo_unmap", unsafe extern "C" fn(Handle, Handle));
    let plane_count = symbol!(
        "gbm_bo_get_plane_count",
        unsafe extern "C" fn(Handle) -> i32
    );
    let export = symbol!(
        "gbm_bo_get_fd_for_plane",
        unsafe extern "C" fn(Handle, i32) -> i32
    );
    let pitch = symbol!(
        "gbm_bo_get_stride_for_plane",
        unsafe extern "C" fn(Handle, i32) -> u32
    );
    let offset = symbol!(
        "gbm_bo_get_offset",
        unsafe extern "C" fn(Handle, i32) -> u32
    );
    let modifier = symbol!("gbm_bo_get_modifier", unsafe extern "C" fn(Handle) -> u64);

    #[cfg(target_os = "linux")]
    let usage = GBM_BO_USE_SCANOUT | GBM_BO_USE_LINEAR;
    #[cfg(target_os = "freebsd")]
    let usage = GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR;
    // SAFETY: This allocates a private offscreen buffer. The SCANOUT flag
    // selects a shareable layout and does not attach the buffer to an output.
    let (handle, fourcc) = formats
        .iter()
        .find_map(|&format| {
            let fourcc = u32::from_le_bytes(format);
            // SAFETY: Each candidate represents an owned packed RGB allocation.
            let handle = unsafe { create(device.device, width, height, fourcc, usage) };
            (!handle.is_null()).then_some((handle, fourcc))
        })
        .ok_or_else(|| inconclusive("GBM could not allocate the offscreen probe surface"))?;
    let buffer = Buffer {
        _device: &device,
        handle,
        destroy,
    };
    // SAFETY: The queried buffer is owned and plane zero is valid after this check.
    if unsafe { plane_count(buffer.handle) } != 1 {
        return Err(inconclusive(
            "GBM returned an unexpected offscreen probe plane count",
        ));
    }
    // SAFETY: Plane zero of the live buffer reports its exported layout.
    let (pitch, offset, modifier) = unsafe {
        (
            pitch(buffer.handle, 0),
            offset(buffer.handle, 0),
            modifier(buffer.handle),
        )
    };
    if pitch < row_bytes || i32::try_from(pitch).is_err() || i32::try_from(offset).is_err() {
        return Err(inconclusive(
            "GBM returned an invalid offscreen probe plane layout",
        ));
    }
    #[cfg(target_os = "freebsd")]
    if modifier != 0 {
        return Err(inconclusive(
            "GBM returned a non-linear FreeBSD probe plane",
        ));
    }

    let mut stride = 0;
    let mut data = ptr::null_mut();
    // SAFETY: The map covers the owned buffer. Both output slots remain live
    // and separate through the call.
    let pixels = unsafe {
        map(
            buffer.handle,
            0,
            0,
            width,
            height,
            GBM_BO_TRANSFER_WRITE,
            &mut stride,
            &mut data,
        )
    };
    if pixels.is_null() || pixels.addr() == usize::MAX {
        return Err(inconclusive(
            "GBM could not map the offscreen probe surface for writing",
        ));
    }
    let mapping = Mapping {
        buffer: &buffer,
        data,
        unmap,
    };
    let stride = stride as usize;
    let row_bytes = row_bytes as usize;
    if stride < row_bytes
        || stride
            .checked_mul(height as usize - 1)
            .and_then(|start| start.checked_add(row_bytes))
            .is_none_or(|bytes| bytes > isize::MAX as usize)
    {
        return Err(inconclusive(
            "GBM returned an invalid offscreen probe mapping stride",
        ));
    }
    for y in 0..height {
        let sample = pixel_for_row(y).to_le();
        for x in (0..row_bytes).step_by(4) {
            // SAFETY: The checked stride covers each row and its final pixel.
            // This exclusively writes owned mapped storage without reading it.
            unsafe {
                pixels
                    .cast::<u8>()
                    .add(y as usize * stride + x)
                    .cast::<u32>()
                    .write_unaligned(sample);
            }
        }
    }
    drop(mapping);

    // SAFETY: GBM transfers a new owned DMA-BUF descriptor for this plane.
    let raw = unsafe { export(buffer.handle, 0) };
    if raw < 0 {
        return Err(inconclusive(
            "GBM could not export the offscreen probe DMA-BUF",
        ));
    }
    // SAFETY: The successful export transferred this descriptor to us.
    let dma_buf = unsafe { OwnedFd::from_raw_fd(raw) };
    Ok(Surface {
        dma_buf,
        pitch,
        offset,
        fourcc,
        modifier,
    })
}
