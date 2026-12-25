//! Windows 11 compositional swapchain. The session's C renderer owns this object
//! and calls it serially on the D3D immediate-context thread. Only the buffers
//! returned by IsAvailable may be drawn into; five buffers are not a queue goal.
use std::{ffi::c_void, ptr};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            CompositionSwapchain::*,
            Direct3D11::*,
            DirectComposition::*,
            Dxgi::{Common::*, *},
        },
        System::{LibraryLoader::*, Threading::WaitForSingleObject},
    },
    core::{GUID, HRESULT, Interface, Owned, Result, s, w},
};

unsafe extern "C" { fn ml_dxgi_wait_for_present(handoff: *mut c_void) -> u64; }

struct Buffer {
    texture: ID3D11Texture2D,
    view: ID3D11RenderTargetView,
    buffer: IPresentationBuffer,
}
struct Composition {
    device: ID3D11Device,
    dcomp: IDCompositionDevice,
    target: IDCompositionTarget,
    manager: IPresentationManager,
    surface: IPresentationSurface,
    _handle: Owned<HANDLE>,
    lost: Owned<HANDLE>,
    stats_event: Option<Owned<HANDLE>>,
    format: DXGI_FORMAT,
    buffers: Vec<Buffer>,
    next: usize,
    acquired: Option<usize>,
    accepted: u64,
    busy: u64,
    independent: u64,
    composed: u64,
}
impl Composition {
    fn open(
        device: &ID3D11Device,
        hwnd: HWND,
        format: DXGI_FORMAT,
        w: u32,
        h: u32,
    ) -> Result<Self> {
        unsafe {
            // dcomp is already loaded via the Windows 8 entry points below.
            // Delay-resolve only the Win11 API, so legacy DXGI still starts.
            let module = GetModuleHandleW(w!("dcomp.dll"))?;
            let entry =
                GetProcAddress(module, s!("CreatePresentationFactory")).ok_or(E_NOINTERFACE)?;
            type CreateFactory =
                unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
            let create: CreateFactory = std::mem::transmute(entry);
            let mut raw = ptr::null_mut();
            create(device.as_raw(), &IPresentationFactory::IID, &mut raw).ok()?;
            let factory = IPresentationFactory::from_raw(raw);
            if factory.IsPresentationSupportedWithIndependentFlip() == 0 {
                return Err(DXGI_ERROR_UNSUPPORTED.into());
            }
            let manager = factory.CreatePresentationManager()?;
            let lost = Owned::new(manager.GetLostEvent()?);
            manager.EnablePresentStatisticsKind(PresentStatisticsKind_IndependentFlipFrame, 1)?;
            manager.EnablePresentStatisticsKind(PresentStatisticsKind_CompositionFrame, 1)?;
            manager.ForceVSyncInterrupt(1)?;
            let handle = Owned::new(DCompositionCreateSurfaceHandle(
                (COMPOSITIONOBJECT_READ | COMPOSITIONOBJECT_WRITE) as u32,
                None,
            )?);
            let surface = manager.CreatePresentationSurface(*handle)?;
            surface.SetTag(surface.as_raw() as usize);
            surface.SetAlphaMode(DXGI_ALPHA_MODE_IGNORE)?;
            surface.SetColorSpace(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)?;
            let dcomp: IDCompositionDevice =
                DCompositionCreateDevice(&device.cast::<IDXGIDevice>()?)?;
            let target = dcomp.CreateTargetForHwnd(hwnd, true)?;
            let visual = dcomp.CreateVisual()?;
            visual.SetContent(&dcomp.CreateSurfaceFromHandle(*handle)?)?;
            let mut state = Self {
                device: device.clone(),
                dcomp,
                target,
                manager,
                surface,
                _handle: handle,
                lost,
                stats_event: None,
                format,
                buffers: Vec::new(),
                next: 0,
                acquired: None,
                accepted: 0,
                busy: 0,
                independent: 0,
                composed: 0,
            };
            state.resize(w, h)?;
            state.target.SetRoot(&visual)?;
            state.dcomp.Commit()?;
            Ok(state)
        }
    }
    fn resize(&mut self, w: u32, h: u32) -> Result<()> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: self.format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED
                | D3D11_RESOURCE_MISC_SHARED_NTHANDLE
                | D3D11_RESOURCE_MISC_SHARED_DISPLAYABLE)
                .0 as u32,
            ..Default::default()
        };
        unsafe {
            let mut buffers = Vec::with_capacity(5);
            for _ in 0..5 {
                let mut texture = None;
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut texture))?;
                let texture = texture.ok_or(E_POINTER)?;
                let mut view = None;
                self.device
                    .CreateRenderTargetView(&texture, None, Some(&mut view))?;
                let buffer = self.manager.AddBufferFromResource(&texture)?;
                buffers.push(Buffer {
                    texture,
                    view: view.ok_or(E_POINTER)?,
                    buffer,
                });
            }
            self.manager.CancelPresentsFrom(1)?;
            self.surface.SetSourceRect(&RECT {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            })?;
            self.buffers = buffers;
            self.acquired = None;
            self.next = 0;
            Ok(())
        }
    }
    fn acquire(&mut self) -> Result<Option<&Buffer>> {
        self.acquired = None;
        unsafe {
            if WaitForSingleObject(*self.lost, 0) != WAIT_TIMEOUT {
                return Err(DXGI_ERROR_DEVICE_REMOVED.into());
            }
            for offset in 0..self.buffers.len() {
                let i = (self.next + offset) % self.buffers.len();
                if self.buffers[i].buffer.IsAvailable()? != 0 {
                    self.acquired = Some(i);
                    self.next = (i + 1) % self.buffers.len();
                    return Ok(Some(&self.buffers[i]));
                }
            }
        }
        self.busy += 1;
        Ok(None)
    }
    fn present(&mut self, target_us: u64, handoff: *mut c_void, enqueue: &mut u64) -> Result<u64> {
        let i = self.acquired.take().ok_or(E_UNEXPECTED)?;
        // The renderer uses absolute QPC microseconds. Presentation
        // Manager timestamps use the same QPC epoch in 100-nanosecond units.
        let value = target_us.checked_mul(10).ok_or(E_INVALIDARG)?;
        unsafe {
            self.manager.SetTargetTime(SystemInterruptTime { value })?;
            self.surface.SetBuffer(&self.buffers[i].buffer)?;
            let id = self.manager.GetNextPresentId();
            // Charge buffer setup against the planned hold. Waiting before
            // SetBuffer would add its variable cost to the release time.
            *enqueue = ml_dxgi_wait_for_present(handoff);
            self.manager.Present()?;
            self.accepted += 1;
            Ok(id)
        }
    }
}
impl Drop for Composition {
    fn drop(&mut self) {
        unsafe {
            let _ = self.manager.CancelPresentsFrom(1);
            let _ = self.target.SetRoot(None);
            let _ = self.dcomp.Commit();
        }
        eprintln!(
            "[composition] IPresentationManager presents {}, independent flip records {}, composition records {}, no free buffer {}",
            self.accepted, self.independent, self.composed, self.busy
        );
    }
}
// Private C ABI: handles and out pointers belong to dxgi.c for the duration of
// each call. acquire transfers one COM reference to each of the two outputs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ml_comp_open(
    dev: *mut c_void,
    hwnd: HWND,
    format: DXGI_FORMAT,
    w: u32,
    h: u32,
    out: *mut *mut Composition,
) -> i32 {
    let Some(dev) = (unsafe { ID3D11Device::from_raw_borrowed(&dev) }) else {
        return E_POINTER.0;
    };
    match Composition::open(dev, hwnd, format, w, h) {
        Ok(c) => {
            unsafe { *out = Box::into_raw(Box::new(c)) };
            0
        }
        Err(e) => e.code().0,
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn ml_comp_close(c: *mut Composition) {
    drop(unsafe { Box::from_raw(c) });
}
#[unsafe(no_mangle)]
extern "C" fn ml_comp_resize(c: &mut Composition, w: u32, h: u32) -> i32 {
    c.resize(w, h).err().map_or(0, |e| e.code().0)
}
#[unsafe(no_mangle)]
extern "C" fn ml_comp_color(c: &Composition, space: DXGI_COLOR_SPACE_TYPE) -> i32 {
    unsafe { c.surface.SetColorSpace(space) }
        .err()
        .map_or(0, |e| e.code().0)
}
#[unsafe(no_mangle)]
extern "C" fn ml_comp_wait_stats(c: &mut Composition) {
    unsafe {
        if c.stats_event.is_none() {
            c.stats_event = c.manager.GetPresentStatisticsAvailableEvent().ok().map(|h| Owned::new(h));
        }
        // The same thread starts the next decode. Network arrivals cannot
        // wake this particular wait, so recheck ingress after at most one tick.
        if let Some(h) = &c.stats_event { WaitForSingleObject(**h, 1); }
        else { std::thread::sleep(std::time::Duration::from_millis(1)); }
    }
}
#[unsafe(no_mangle)]
extern "C" fn ml_comp_cancel(c: &mut Composition) {
    c.acquired = None;
    unsafe {
        let _ = c.manager.CancelPresentsFrom(1);
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn ml_comp_acquire(
    c: &mut Composition,
    texture: *mut *mut c_void,
    view: *mut *mut c_void,
) -> i32 {
    match c.acquire() {
        Ok(Some(b)) => {
            unsafe {
                *texture = b.texture.clone().into_raw();
                *view = b.view.clone().into_raw();
            }
            0
        }
        Ok(None) => 1,
        Err(e) => e.code().0,
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn ml_comp_present(c: &mut Composition, target_us: u64, os_id: *mut u64, handoff: *mut c_void, enqueue: &mut u64) -> i32 {
    match c.present(target_us, handoff, enqueue) {
        Ok(id) => {
            unsafe { *os_id = id };
            0
        }
        Err(e) => e.code().0,
    }
}
// Return one record per call; caller bounds the drain and correlates the
// present ID and physical output. A composition record is NOT a display event.
#[unsafe(no_mangle)]
unsafe extern "C" fn ml_comp_stat(
    c: &mut Composition,
    os_id: *mut u64,
    time_us: *mut u64,
    adapter: *mut LUID,
    source: *mut u32,
) -> i32 {
    unsafe {
        let Ok(s) = c.manager.GetNextPresentStatistics() else {
            return 0;
        };
        if s.GetKind() == PresentStatisticsKind_CompositionFrame {
            c.composed += 1;
            return 1;
        }
        if let Ok(f) = s.cast::<IIndependentFlipFramePresentStatistics>() {
            c.independent += 1;
            if f.GetContentTag() == c.surface.as_raw() as usize {
                *os_id = f.GetPresentId();
                *time_us = f.GetDisplayedTime().value / 10;
                *adapter = f.GetOutputAdapterLUID();
                *source = f.GetOutputVidPnSourceId();
                return 2;
            }
        }
        1
    }
}
