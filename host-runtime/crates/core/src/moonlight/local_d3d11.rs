//! The only transferable handles here are new copies of the broker's texture.
//! Resolve each authenticated loopback endpoint through Windows, never using
//! a PID, destination handle or source handle supplied by a peer.
#![allow(unsafe_code)]
use std::{
    io,
    net::{Ipv4Addr, TcpStream},
    num::NonZeroUsize,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{Arc, mpsc},
};
use streaming_host_sdk::{
    encoder::{EncoderFrame, NativeFrame},
    stream::shared_texture::{CAPTURE, ENCODE, Offer, PROCESS, Picture},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, HMODULE},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::*,
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                *,
            },
        },
    },
    core::{Interface, PCWSTR},
};
use windows_sys::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_INSUFFICIENT_BUFFER},
    NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_CONNECTIONS,
    },
    Networking::WinSock::AF_INET,
    System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE},
};

fn peer_pid(socket: &TcpStream) -> io::Result<u32> {
    let (src, dst) = (socket.peer_addr()?, socket.local_addr()?);
    let local = Ipv4Addr::LOCALHOST;
    if src.ip() != local || dst.ip() != local {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut words = vec![0u32; 1024];
    for _ in 0..3 {
        let mut len = (words.len() * 4) as u32;
        // SAFETY: DWORD-aligned storage of len bytes, written synchronously.
        let status = unsafe {
            GetExtendedTcpTable(
                words.as_mut_ptr().cast(),
                &mut len,
                0,
                AF_INET.into(),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER && len <= 16 * 1024 * 1024 {
            words.resize((len as usize).div_ceil(4), 0);
            continue;
        }
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let count = words[0] as usize;
        if count > (words.len() - 1) * 4 / size_of::<MIB_TCPROW_OWNER_PID>() {
            break;
        }
        // SAFETY: the table starts with one DWORD and count DWORD-aligned rows.
        let rows = unsafe {
            std::slice::from_raw_parts(words[1..].as_ptr().cast::<MIB_TCPROW_OWNER_PID>(), count)
        };
        let ip = u32::from_ne_bytes(local.octets());
        if let Some(row) = rows.iter().find(|r| {
            r.dwLocalAddr == ip
                && r.dwRemoteAddr == ip
                && u16::from_be(r.dwLocalPort as u16) == src.port()
                && u16::from_be(r.dwRemotePort as u16) == dst.port()
                && r.dwOwningPid != 0
        }) {
            return Ok(row.dwOwningPid);
        }
        break;
    }
    Err(io::ErrorKind::PermissionDenied.into())
}

fn duplicate(socket: &TcpStream, texture: &OwnedHandle) -> io::Result<NonZeroUsize> {
    let pid = peer_pid(socket)?;
    // SAFETY: OpenProcess returns a new process reference. Pin and recheck
    // the endpoint before duplicating the broker-owned resource into it.
    let raw = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, pid) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    if peer_pid(socket)? != pid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut handle = std::ptr::null_mut();
    if unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            texture.as_raw_handle(),
            process.as_raw_handle(),
            &mut handle,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    NonZeroUsize::new(handle as usize).ok_or(io::ErrorKind::InvalidData.into())
}

fn device(identity: &str) -> io::Result<(ID3D11Device, ID3D11DeviceContext)> {
    // SAFETY: keep the exact hardware adapter from the capture inventory alive
    // during D3D device creation. Only the capture relay uses its context.
    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory1>()?;
        for i in 0.. {
            let adapter = factory.EnumAdapters1(i)?;
            let desc = adapter.GetDesc1()?;
            let id = desc.AdapterLuid;
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
                || identity != format!("dxgi:{:08x}:{:08x}", id.HighPart as u32, id.LowPart)
            {
                continue;
            }
            let (mut dev, mut ctx) = (None, None);
            D3D11CreateDevice(
                &adapter.cast::<IDXGIAdapter>()?,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )?;
            return Ok((
                dev.ok_or(io::ErrorKind::Unsupported)?,
                ctx.ok_or(io::ErrorKind::Unsupported)?,
            ));
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

fn acquire(mutex: &IDXGIKeyedMutex, key: u64, ms: u32) -> io::Result<bool> {
    // Positive WAIT_ABANDONED and WAIT_TIMEOUT are not successful leases.
    match unsafe { (mutex.vtable().AcquireSync)(mutex.as_raw(), key, ms) }.0 {
        0 => Ok(true),
        258 => Ok(false),
        _ => Err(io::Error::other("invalid keyed mutex")),
    }
}

pub(super) struct Exchange {
    _texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    handle: OwnedHandle,
    offer: Offer,
}
impl Exchange {
    pub(super) fn new(adapter: &str, (width, height): (u32, u32)) -> io::Result<Self> {
        let (dev, _) = device(adapter)?;
        let layout = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX)
                .0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        // SAFETY: one initialized layout, no initial data and one owned output.
        unsafe { dev.CreateTexture2D(&layout, None, Some(&mut texture))? };
        let texture = texture.ok_or(io::ErrorKind::Unsupported)?;
        let mutex = texture.cast()?;
        let resource = texture.cast::<IDXGIResource1>()?;
        let handle = unsafe {
            resource.CreateSharedHandle(
                None,
                DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                PCWSTR::null(),
            )?
        };
        if handle.is_invalid() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let offer = Offer {
            handle: NonZeroUsize::new(handle.0 as usize).ok_or(io::ErrorKind::InvalidData)?,
            width,
            height,
        };
        // SAFETY: exactly one owner of this new unnamed NT handle.
        Ok(Self {
            _texture: texture,
            mutex,
            handle: unsafe { OwnedHandle::from_raw_handle(handle.0) },
            offer,
        })
    }

    pub(super) fn share(&self, socket: &mut TcpStream) -> io::Result<()> {
        Offer {
            handle: duplicate(socket, &self.handle)?,
            ..self.offer
        }
        .send(socket)
    }

    pub(super) fn output(
        self: &Arc<Self>,
        picture: Picture,
        retired: mpsc::SyncSender<()>,
    ) -> NativeFrame {
        self.offer.output(
            picture,
            Lease {
                _texture: self.clone(),
                retired,
            },
        )
    }

    // A staged picture may be discarded before encoder acquisition. After
    // the last lease either 2 (skipped) or 0 (encoded) must be available.
    pub(super) fn recycle(&self) -> io::Result<()> {
        if !acquire(&self.mutex, ENCODE, 0)? && !acquire(&self.mutex, CAPTURE, 250)? {
            return Err(io::ErrorKind::TimedOut.into());
        }
        unsafe { self.mutex.ReleaseSync(CAPTURE)? };
        Ok(())
    }
}
struct Lease {
    _texture: Arc<Exchange>,
    retired: mpsc::SyncSender<()>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.retired.try_send(());
    }
}

pub(super) struct Capture {
    device: ID3D11Device1,
    ctx: ID3D11DeviceContext,
    target: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    offer: Offer,
}

impl Capture {
    pub(super) fn open(
        socket: &TcpStream,
        adapter: &str,
        first: &EncoderFrame,
    ) -> io::Result<Self> {
        let offer = Offer::receive(socket)?;
        // SAFETY: the authenticated broker duplicated one new NT handle into
        // this process. OpenSharedResource1 retains its own COM reference.
        let handle = unsafe { OwnedHandle::from_raw_handle(offer.handle.get() as _) };
        let (dev, ctx) = device(adapter)?;
        let device = dev.cast::<ID3D11Device1>()?;
        let target = unsafe {
            device.OpenSharedResource1::<ID3D11Texture2D>(HANDLE(handle.as_raw_handle()))?
        };
        let mutex = target.cast()?;
        let capture = Self {
            device,
            ctx,
            target,
            mutex,
            offer,
        };
        capture.input(first)?;
        Ok(capture)
    }
    fn input(&self, frame: &EncoderFrame) -> io::Result<ID3D11Texture2D> {
        let EncoderFrame::Native(native) = frame else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        if !self.offer.accepts(native) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // SAFETY: the capture lease pins this handle and the read-only source.
        let input = unsafe {
            self.device.OpenSharedResource1::<ID3D11Texture2D>(HANDLE(
                native.resource.handle().get() as _,
            ))?
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { input.GetDesc(&mut desc) };
        if (desc.Width, desc.Height) != (self.offer.width, self.offer.height)
            || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.MipLevels != 1
            || desc.ArraySize != 1
            || desc.SampleDesc.Count != 1
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(input)
    }

    pub(super) fn copy(&self, frame: &EncoderFrame) -> io::Result<Picture> {
        let source = self.input(frame)?;
        if !acquire(&self.mutex, CAPTURE, 250)? {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // SAFETY: matching resources on this device, exclusive keyed access.
        unsafe {
            self.ctx.CopyResource(&self.target, &source);
            self.mutex.ReleaseSync(PROCESS)?;
            self.device.GetDeviceRemovedReason()?;
        }
        Ok(Picture {
            sequence: frame.sequence(),
            timestamp_ns: frame.timestamp_ns(),
        })
    }
}

#[cfg(test)]
#[path = "local_gpu_tests.rs"]
mod tests;
