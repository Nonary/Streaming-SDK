//! D3D11 source snapshots and synthetic qualification, both scoped to the
//! Vulkan device's DXGI adapter. A keyed source stays owned through copy end.

use super::Result;
use ::windows::{
    Win32::{
        Foundation::{HANDLE, HMODULE, LUID},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_FENCE_FLAG_SHARED,
                D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
                D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device5,
                ID3D11DeviceContext4, ID3D11Fence, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
                    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
                    DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_SHARED_RESOURCE_READ,
                DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter, IDXGIFactory4, IDXGIKeyedMutex,
                IDXGIResource1,
            },
        },
    },
    core::{Interface, PCWSTR},
};
use std::{
    num::NonZeroUsize,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    time::{Duration, Instant},
};
use vibeshine_sdk::encoder::{
    ColorInfo, ColorRange, ColorSpace, EncoderConfig, FrameKind, NativeFormat, NativeFrame,
    NativeResource, NativeSync, PixelFormat,
};

const WAIT: Duration = Duration::from_millis(100);

struct Share {
    texture: ID3D11Texture2D,
    surface_handle: OwnedHandle,
    fence: ID3D11Fence,
    fence_handle: OwnedHandle,
}

impl Share {
    fn new(
        device: &ID3D11Device5,
        desc: &D3D11_TEXTURE2D_DESC,
        initial: Option<&D3D11_SUBRESOURCE_DATA>,
    ) -> Result<Self> {
        // SAFETY: the descriptor defines one subresource, which optional initial
        // data covers for this call. Every returned handle is owned immediately.
        unsafe {
            let mut texture = None;
            device
                .CreateTexture2D(desc, initial.map(std::ptr::from_ref), Some(&mut texture))
                .map_err(|_| "D3D11 refused the shared texture configuration")?;
            let texture: ID3D11Texture2D =
                texture.ok_or("D3D11 did not return the shared texture")?;
            let resource: IDXGIResource1 = texture
                .cast()
                .map_err(|_| "The D3D11 texture cannot export an NT handle")?;
            let access = (DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE).0;
            let surface_handle = resource
                .CreateSharedHandle(None, access, PCWSTR::null())
                .map_err(|_| "DXGI could not export the D3D11 texture")?;
            let surface_handle = own_handle(surface_handle)?;
            let mut fence = None;
            device
                .CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence)
                .map_err(|_| "D3D11 could not create a shared fence")?;
            let fence: ID3D11Fence = fence.ok_or("D3D11 did not return the shared fence")?;
            let fence_handle = fence
                .CreateSharedHandle(None, 0x1000_0000, PCWSTR::null())
                .map_err(|_| "D3D11 could not export the shared fence")?;
            let fence_handle = own_handle(fence_handle)?;
            Ok(Self {
                texture,
                surface_handle,
                fence,
                fence_handle,
            })
        }
    }

    fn frame(
        &self,
        config: &EncoderConfig,
        color: Option<ColorInfo>,
        sequence: u64,
        timestamp_ns: u64,
        value: u64,
    ) -> Result<NativeFrame> {
        let FrameKind::Native(format) = config.input else {
            return Err("A shared D3D11 frame requires a native configuration");
        };
        let surface = self
            .surface_handle
            .try_clone()
            .map_err(|_| "Could not duplicate the D3D11 texture handle")?;
        let fence = self
            .fence_handle
            .try_clone()
            .map_err(|_| "Could not duplicate the D3D11 fence handle")?;
        let surface_id = NonZeroUsize::new(surface.as_raw_handle() as usize)
            .ok_or("D3D11 returned an empty shared texture handle")?;
        let fence_id = NonZeroUsize::new(fence.as_raw_handle() as usize)
            .ok_or("D3D11 returned an empty shared fence handle")?;
        Ok(NativeFrame {
            width: config.width,
            height: config.height,
            format,
            color,
            sequence,
            timestamp_ns,
            subresource_index: 0,
            resource: NativeResource::new(
                surface_id,
                NativeSync::WindowsFence {
                    shared_handle: fence_id,
                    value,
                },
                (surface, fence, self.texture.clone(), self.fence.clone()),
            ),
        })
    }
}

pub(super) struct Snapshot {
    share: Share,
    fence_value: u64,
    uncertain: bool,
}

pub(super) enum SnapshotResult {
    Ready(NativeFrame),
    Busy(NativeFrame),
}

impl Snapshot {
    pub(super) fn new(device: &Device, config: &EncoderConfig) -> Result<Self> {
        let (format, _) = input_format(config)?;
        let share = Share::new(&device.device, &texture_desc(config, format), None)?;
        Ok(Self {
            share,
            fence_value: 0,
            uncertain: false,
        })
    }

    pub(super) fn uncertain(&self) -> bool {
        self.uncertain
    }

    pub(super) fn copy(
        &mut self,
        device: &Device,
        frame: NativeFrame,
        config: &EncoderConfig,
        acquire_key: u64,
        release_key: u64,
    ) -> Result<SnapshotResult> {
        let next = self
            .fence_value
            .checked_add(1)
            .ok_or("The D3D11 copy fence reached its limit")?;
        // SAFETY: these interfaces are used on their owning thread. The SDK
        // holds the source handle until the copy fence proves completion.
        unsafe {
            let source = device.open(&frame, config, true)?;
            let keyed: IDXGIKeyedMutex = source
                .cast()
                .map_err(|_| "The D3D11 texture has no keyed mutex")?;
            // WAIT_TIMEOUT and WAIT_ABANDONED are positive HRESULT values.
            // Inspect the raw result so neither is treated as ownership.
            let state = (Interface::vtable(&keyed).AcquireSync)(
                keyed.as_raw(),
                acquire_key,
                WAIT.as_millis() as u32,
            );
            match state.0 {
                0 => (),
                0x102 => return Ok(SnapshotResult::Busy(frame)),
                0x80 => {
                    self.uncertain = true;
                    std::mem::forget((frame, source, keyed));
                    return Err("The D3D11 capture mutex was abandoned by its previous owner");
                }
                _ => return Err("D3D11 could not acquire the texture's keyed mutex"),
            }
            device.context.CopyResource(&self.share.texture, &source);
            let signaled = device.context.Signal(&self.share.fence, next).is_ok();
            device.context.Flush();
            self.fence_value = next;
            let deadline = Instant::now() + WAIT;
            let completed = loop {
                let value = self.share.fence.GetCompletedValue();
                if value == u64::MAX || !signaled {
                    break false;
                }
                if value >= next {
                    break true;
                }
                if Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(Duration::from_micros(200));
            };
            if !completed {
                self.uncertain = true;
                // Keep the exact capture lease, held mutex and copy resources
                // alive if the driver cannot establish that the source read ended.
                std::mem::forget((
                    frame,
                    source,
                    keyed,
                    device.device.clone(),
                    device.context.clone(),
                    self.share.texture.clone(),
                    self.share.fence.clone(),
                ));
                return Err(
                    "The D3D11 copy fence could not establish that the capture read has completed",
                );
            }
            let state = (Interface::vtable(&keyed).ReleaseSync)(keyed.as_raw(), release_key);
            if state.0 != 0 {
                self.uncertain = true;
                std::mem::forget((frame, source, keyed));
                return Err(
                    "The capture copy finished, but D3D11 could not release its keyed mutex",
                );
            }
            self.share
                .frame(
                    config,
                    frame.color,
                    frame.sequence,
                    frame.timestamp_ns,
                    next,
                )
                .map(SnapshotResult::Ready)
        }
    }
}

pub(super) fn probe_presentation(device: &Device, config: &EncoderConfig) -> Result<NativeFrame> {
    let (format, texel) = input_format(config)?;
    let sc_rgb = format == DXGI_FORMAT_R16G16B16A16_FLOAT;
    let sdr =
        sc_rgb || format == DXGI_FORMAT_B8G8R8A8_UNORM || format == DXGI_FORMAT_R8G8B8A8_UNORM;
    let bytes_per_texel = if sc_rgb { 8 } else { 4 };
    let bytes_per_row = config
        .width
        .checked_mul(bytes_per_texel)
        .ok_or("The D3D11 probe row is too large")?;
    let pixels = config
        .width
        .checked_mul(config.height)
        .filter(|&pixels| pixels <= 8192 * 8192)
        .ok_or("The D3D11 probe presentation is too large")?;
    let initialized = texel.to_le_bytes();
    let mut fixture = Vec::<u8>::new();
    fixture
        .try_reserve_exact((pixels * bytes_per_texel) as usize)
        .map_err(|_| "Could not allocate D3D11 probe pixels")?;
    for _ in 0..pixels {
        fixture.extend_from_slice(&initialized[..bytes_per_texel as usize]);
    }
    let source = D3D11_SUBRESOURCE_DATA {
        pSysMem: fixture.as_ptr().cast(),
        SysMemPitch: bytes_per_row,
        SysMemSlicePitch: 0,
    };
    let share = Share::new(&device.device, &texture_desc(config, format), Some(&source))?;
    // SAFETY: the fence and texture are on this device and survive the signal.
    unsafe {
        device
            .context
            .Signal(&share.fence, 1)
            .map_err(|_| "D3D11 could not signal the probe texture initialization")?;
        device.context.Flush();
    }
    share.frame(
        config,
        Some(ColorInfo {
            space: if sdr {
                ColorSpace::Srgb
            } else {
                config.color.space
            },
            range: ColorRange::Full,
            hdr: None,
        }),
        0,
        0,
        1,
    )
}

pub(super) struct Device {
    pub(super) adapter: IDXGIAdapter,
    pub(super) device: ID3D11Device5,
    pub(super) context: ID3D11DeviceContext4,
}

impl Device {
    pub(super) fn new(luid: [u8; 8]) -> Result<Self> {
        let luid = LUID {
            LowPart: u32::from_le_bytes(luid[..4].try_into().unwrap()),
            HighPart: i32::from_le_bytes(luid[4..].try_into().unwrap()),
        };
        // SAFETY: D3D11 returns owned interfaces on the adapter selected by DXGI.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))
                .map_err(|_| "Could not create the DXGI factory")?;
            let adapter: IDXGIAdapter = factory
                .EnumAdapterByLuid(luid)
                .map_err(|_| "DXGI cannot find the Vulkan encoder's exact adapter")?;
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|_| "The selected DXGI adapter could not create a D3D11 device")?;
            let device = device
                .ok_or("D3D11 did not return its device")?
                .cast()
                .map_err(|_| "The D3D11 device does not support shared fences")?;
            let context = context
                .ok_or("D3D11 did not return its immediate context")?
                .cast()
                .map_err(|_| "The D3D11 context does not support shared fences")?;
            Ok(Self {
                adapter,
                device,
                context,
            })
        }
    }

    pub(super) fn export_conversion_fence(&self) -> Result<OwnedHandle> {
        let mut fence = None;
        // SAFETY: D3D11 writes a live shared fence to this output pointer.
        // The exported NT handle keeps the fence alive after COM release.
        unsafe {
            self.device
                .CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence)
                .map_err(|_| "D3D11 could not create the converted-plane release fence")?;
            let fence: ID3D11Fence =
                fence.ok_or("D3D11 did not return the converted-plane release fence")?;
            own_handle(
                fence
                    .CreateSharedHandle(None, 0x1000_0000, PCWSTR::null())
                    .map_err(|_| "D3D11 could not export the converted-plane release fence")?,
            )
        }
    }

    pub(super) fn create_conversion_plane(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<(ID3D11Texture2D, OwnedHandle)> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_UNORDERED_ACCESS).0 as u32,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE).0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        // SAFETY: a complete one-subresource texture descriptor stays live
        // through the call. The returned NT handle is immediately owned.
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(|_| "D3D11 could not allocate a GPU conversion plane")?;
            let texture: ID3D11Texture2D =
                texture.ok_or("D3D11 did not return the conversion plane")?;
            let resource: IDXGIResource1 = texture
                .cast()
                .map_err(|_| "The D3D11 conversion plane cannot export an NT handle")?;
            let access = (DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE).0;
            let handle = resource
                .CreateSharedHandle(None, access, PCWSTR::null())
                .map_err(|_| "DXGI could not export the conversion plane")?;
            Ok((texture, own_handle(handle)?))
        }
    }

    pub(super) fn open(
        &self,
        frame: &NativeFrame,
        config: &EncoderConfig,
        keyed: bool,
    ) -> Result<ID3D11Texture2D> {
        let (format, _) = input_format(config)?;
        // SAFETY: the handle stays live in the frame and OpenSharedResource1
        // checks its type and the resource's compatibility with this adapter.
        let source: ID3D11Texture2D = unsafe {
            self.device
                .OpenSharedResource1(HANDLE(frame.resource.handle().get() as _))
        }
        .map_err(|_| "D3D11 could not open the capture texture on the encoder's adapter")?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: source is a live D3D11 texture and desc is a writable output.
        unsafe { source.GetDesc(&mut desc) };
        let actual_keyed = (desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32) != 0;
        let sampled = (desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32) != 0;
        if desc.Width != config.width
            || desc.Height != config.height
            || desc.Format != format
            || desc.SampleDesc.Count != 1
            || desc.MipLevels != 1
            || desc.ArraySize != 1
            || actual_keyed != keyed
            || (!keyed && !sampled)
        {
            return Err(
                "The opened D3D11 texture does not match the negotiated layout and synchronization",
            );
        }
        Ok(source)
    }
}

fn input_format(config: &EncoderConfig) -> Result<(DXGI_FORMAT, u64)> {
    match config.input {
        FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Bgra8)) => {
            Ok((DXGI_FORMAT_B8G8R8A8_UNORM, 0xff28_93cd))
        }
        FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Rgba8)) => {
            Ok((DXGI_FORMAT_R8G8B8A8_UNORM, 0xffcd_9328))
        }
        FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Rgb10a2)) => {
            Ok((DXGI_FORMAT_R10G10B10A2_UNORM, 0xe1c4_54b2))
        }
        FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Rgba16Float)) => {
            // Uniform linear scRGB 0.25, with opaque alpha.
            Ok((DXGI_FORMAT_R16G16B16A16_FLOAT, 0x3c00_3400_3400_3400))
        }
        _ => Err("The requested pixel format has no shared D3D11 layout"),
    }
}

fn texture_desc(config: &EncoderConfig, format: DXGI_FORMAT) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: config.width,
        Height: config.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE).0 as u32,
    }
}

pub(super) fn own_handle(handle: HANDLE) -> Result<OwnedHandle> {
    if handle.is_invalid() {
        return Err("D3D11 returned an invalid shared handle");
    }
    // SAFETY: CreateSharedHandle returned a new caller-owned NT handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}
