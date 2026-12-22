//! Sunshine driver control protocol 3.7+. Wire layout is from the versioned
//! libvirtualdisplay producer pinned by Vibeshine Canary at b6874684.
#![allow(unsafe_code)]

use std::mem::{offset_of, size_of};
use windows::{
    Win32::{
        Devices::DeviceAndDriverInstallation::*,
        Foundation::{
            CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, GENERIC_READ,
            GENERIC_WRITE, HANDLE, LUID,
        },
        Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
        Storage::FileSystem::*,
        System::IO::DeviceIoControl,
    },
    core::{GUID, PCWSTR},
};

use super::{Failure, Target};
use crate::Mode;

const INTERFACE: GUID = GUID::from_u128(0x5f894d6c_3a69_48a2_86ef_e4c671932d63);
const NAMESPACE: [u8; 16] = *b"\x84\x42\x86\xa2\xfe\x77\x36\x43\xa8\x28\x00\xfe\xec\x89\xeb\xac";
const GET_VERSION: u32 = ioctl(0x900, 0);
const REMOVE: u32 = ioctl(0x902, 3);
const FEED: u32 = ioctl(0x903, 3);
const QUERY_LEASE: u32 = ioctl(0x905, 1);
const QUERY_STATE: u32 = ioctl(0x908, 1);
const CREATE_OWNED: u32 = ioctl(0x90c, 3);
const TIMEOUT_MS: u32 = 10_000;
const MIN_LEASE_ID: u64 = 0x6000_0000_0000_0000;
const MAX_STATE_ENTRIES: usize = 16;
const STATE_ENTRY_BYTES: usize = 104;

const fn ioctl(function: u32, access: u32) -> u32 {
    (0x22 << 16) | (access << 14) | (function << 2)
}

#[derive(Clone, Copy)]
pub(super) struct LeaseIds {
    id: u64,
    display: u64,
    owner_capability: [u8; 32],
}

pub(super) struct Driver {
    handle: HANDLE,
    interface: Vec<u16>,
}

impl Drop for Driver {
    fn drop(&mut self) {
        // SAFETY: The open call created this exclusive handle value.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

impl Driver {
    pub(super) fn open(write: bool) -> Result<Self, Failure> {
        let interface = control_interface()?;
        // SAFETY: The configuration manager supplied this terminated path.
        // Retain a non-overlapped handle only on the scoped worker thread.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(interface.as_ptr()),
                GENERIC_READ.0 | if write { GENERIC_WRITE.0 } else { 0 },
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|_| Failure::DriverAccess)?;
        let driver = Self { handle, interface };
        let response = driver.response::<24>(GET_VERSION, &[])?;
        if u16::from_le_bytes(response[16..18].try_into().unwrap()) != 3
            || u16::from_le_bytes(response[18..20].try_into().unwrap()) < 7
        {
            return Err(Failure::Protocol);
        }
        Ok(driver)
    }

    pub(super) fn instance(&self) -> Result<String, Failure> {
        interface_instance(&self.interface).ok_or(Failure::Source)
    }

    pub(super) fn allocate(
        &self,
        display: Option<std::num::NonZeroU64>,
    ) -> Result<LeaseIds, Failure> {
        let mut entropy = [0u8; 48];
        // SAFETY: BCrypt writes to the initialized buffer using the system RNG.
        if !unsafe { BCryptGenRandom(None, &mut entropy, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }.is_ok()
        {
            return Err(Failure::Randomness);
        }
        let lease = LeaseIds {
            id: read64(&entropy, 0) | MIN_LEASE_ID,
            display: display.map_or_else(|| read64(&entropy, 8), std::num::NonZeroU64::get),
            owner_capability: entropy[16..].try_into().unwrap(),
        };
        if lease.display == 0 || lease.owner_capability == [0; 32] {
            return Err(Failure::Randomness);
        }
        if self
            .state()?
            .entries()
            .any(|row| read64(row, 8) == lease.id || read64(row, 16) == lease.display)
            || read32(&self.query_lease(lease)?, 36) != 0
        {
            return Err(Failure::Busy);
        }
        Ok(lease)
    }

    fn create_request(lease: LeaseIds, mode: Mode, name: Option<&str>) -> [u8; 128] {
        let mut request = message::<128>();
        put(&mut request, 16, lease.id.to_le_bytes());
        put(&mut request, 24, lease.display.to_le_bytes());
        put(&mut request, 32, mode.width.to_le_bytes());
        put(&mut request, 36, mode.height.to_le_bytes());
        put(&mut request, 40, 600u32.to_le_bytes());
        put(&mut request, 44, 340u32.to_le_bytes());
        put(&mut request, 48, mode.refresh_millihz.to_le_bytes());
        put(&mut request, 52, TIMEOUT_MS.to_le_bytes());
        // The driver requires printable ASCII in a 32-byte NUL-terminated field.
        let title = name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("Vibeshine Virtual Screen");
        for (byte, ch) in request[56..87].iter_mut().zip(title.chars()) {
            *byte = if ch.is_ascii_graphic() || ch == ' ' {
                ch as u8
            } else {
                b'?'
            };
        }
        put(&mut request, 88, u32::from(name.is_none()).to_le_bytes());
        put(&mut request, 96, lease.owner_capability);
        request
    }

    pub(super) fn create(
        &self,
        lease: LeaseIds,
        mode: Mode,
        name: Option<&str>,
    ) -> Result<Target, Failure> {
        let request = Self::create_request(lease, mode, name);
        let response = self
            .response::<56>(CREATE_OWNED, &request)
            .map_err(|_| Failure::Create)?;
        if read64(&response, 16) != lease.id
            || read64(&response, 24) != lease.display
            || !(TIMEOUT_MS..=300_000).contains(&read32(&response, 48))
        {
            return Err(Failure::Protocol);
        }
        Ok(Target {
            adapter: LUID {
                LowPart: read32(&response, 32),
                HighPart: read32(&response, 36) as i32,
            },
            id: read32(&response, 40),
            connector: read32(&response, 44),
        })
    }

    pub(super) fn feed(
        &self,
        lease: LeaseIds,
        connector: u32,
        product: u16,
    ) -> Result<(), Failure> {
        let state = self.state().map_err(|_| Failure::Lease)?;
        let mut owned = state.entries().filter(|row| {
            read32(row, 0) == 2
                && read64(row, 8) == lease.id
                && read64(row, 16) == lease.display
                && read32(row, 40) == connector
                && read32(row, 44) == u32::from(product)
        });
        if owned.next().is_none() || owned.next().is_some() {
            return Err(Failure::Lease);
        }
        self.operation(FEED, &lease_message(lease))
            .map_err(|_| Failure::Lease)
    }

    pub(super) fn remove(&self, lease: LeaseIds) -> Result<(), Failure> {
        let mut request = message::<32>();
        put(&mut request, 16, lease.id.to_le_bytes());
        put(&mut request, 24, lease.display.to_le_bytes());
        if self.operation(REMOVE, &request).is_err() {
            // The create reply could have been lost or the lease already
            // reaped. Inspect the exact IDs before treating removal as clean.
            let state = self.state().map_err(|_| Failure::Release)?;
            if state
                .entries()
                .any(|row| read64(row, 8) == lease.id && read64(row, 16) == lease.display)
            {
                return Err(Failure::Release);
            }
        }
        Ok(())
    }

    pub(super) fn lease_gone(&self, lease: LeaseIds) -> Result<bool, Failure> {
        let reply = self.query_lease(lease)?;
        // The lease store may retain an empty lease until expiry. A matching
        // owned display and a pending departure both keep retirement fenced.
        Ok(read32(&reply, 24) == 0 && read32(&reply, 40) == 0)
    }

    fn query_lease(&self, lease: LeaseIds) -> Result<[u8; 48], Failure> {
        let reply = self.response::<48>(QUERY_LEASE, &lease_message(lease))?;
        if read64(&reply, 16) != lease.id {
            return Err(Failure::Protocol);
        }
        Ok(reply)
    }

    pub(super) fn inspect(&self) -> Result<(), Failure> {
        self.state().map(|_| ())
    }

    #[cfg(test)]
    pub(super) fn inventory_counts(&self) -> Result<(u32, u32), Failure> {
        let state = self.state()?;
        Ok((read32(&state.reply, 16), read32(&state.reply, 20)))
    }

    pub(super) fn confirm_permanent(&self, product: u16) -> Result<(), Failure> {
        let state = self.state()?;
        let mut candidates = state
            .entries()
            .filter(|row| read32(row, 0) == 1 && read32(row, 44) == u32::from(product));
        if candidates.next().is_none() || candidates.next().is_some() {
            return Err(Failure::Source);
        }
        Ok(())
    }

    fn state(&self) -> Result<DisplayState, Failure> {
        let reply = self.response::<1696>(QUERY_STATE, &[])?;
        let count = read32(&reply, 24) as usize;
        if count > MAX_STATE_ENTRIES {
            return Err(Failure::Protocol);
        }
        Ok(DisplayState { reply, count })
    }

    fn operation(&self, ioctl: u32, request: &[u8]) -> Result<(), Failure> {
        (self.call(ioctl, request, &mut [])? == 0)
            .then_some(())
            .ok_or(Failure::Protocol)
    }

    fn response<const N: usize>(&self, ioctl: u32, request: &[u8]) -> Result<[u8; N], Failure> {
        let mut response = [0u8; N];
        if self.call(ioctl, request, &mut response)? != N as u32
            || !response.starts_with(&NAMESPACE)
        {
            return Err(Failure::Protocol);
        }
        Ok(response)
    }

    fn call(&self, ioctl: u32, input: &[u8], output: &mut [u8]) -> Result<u32, Failure> {
        let mut returned = 0;
        // SAFETY: The initialized Rust buffers remain valid for the entire
        // synchronous buffered request; empty buffers use null pointers.
        unsafe {
            DeviceIoControl(
                self.handle,
                ioctl,
                (!input.is_empty()).then_some(input.as_ptr().cast()),
                input.len() as u32,
                (!output.is_empty()).then_some(output.as_mut_ptr().cast()),
                output.len() as u32,
                Some(&mut returned),
                None,
            )
        }
        .map_err(|_| Failure::DriverAccess)?;
        Ok(returned)
    }
}

struct DisplayState {
    reply: [u8; 1696],
    count: usize,
}

impl DisplayState {
    fn entries(&self) -> impl Iterator<Item = &[u8]> {
        self.reply[32..]
            .chunks_exact(STATE_ENTRY_BYTES)
            .take(self.count)
    }
}

fn message<const N: usize>() -> [u8; N] {
    let mut message = [0u8; N];
    put(&mut message, 0, NAMESPACE);
    message
}

fn lease_message(lease: LeaseIds) -> [u8; 32] {
    let mut message = message::<32>();
    put(&mut message, 16, lease.id.to_le_bytes());
    put(&mut message, 24, TIMEOUT_MS.to_le_bytes());
    message
}

fn put<const N: usize>(buffer: &mut [u8], offset: usize, value: [u8; N]) {
    buffer[offset..offset + N].copy_from_slice(&value);
}

fn read32(buffer: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(buffer[offset..offset + 4].try_into().unwrap())
}

fn read64(buffer: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(buffer[offset..offset + 8].try_into().unwrap())
}

fn control_interface() -> Result<Vec<u16>, Failure> {
    // SAFETY: The GUID selects the installed Sunshine device interface.
    let set = DeviceSet(
        unsafe {
            SetupDiGetClassDevsW(
                Some(&INTERFACE),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        }
        .map_err(|_| Failure::DriverAccess)?,
    );
    let mut first = interface_data();
    let mut extra = interface_data();
    // SAFETY: The set and writable interface data structures are initialized.
    if let Err(error) =
        unsafe { SetupDiEnumDeviceInterfaces(set.0, None, &INTERFACE, 0, &mut first) }
    {
        return Err(if error.code() == ERROR_NO_MORE_ITEMS.to_hresult() {
            Failure::Unavailable
        } else {
            Failure::DriverAccess
        });
    }
    match unsafe { SetupDiEnumDeviceInterfaces(set.0, None, &INTERFACE, 1, &mut extra) } {
        Err(error) if error.code() == ERROR_NO_MORE_ITEMS.to_hresult() => {}
        Ok(()) => return Err(Failure::AmbiguousDriver),
        Err(_) => return Err(Failure::DriverAccess),
    }
    let mut required = 0;
    // SAFETY: The first call only asks SetupAPI for the required buffer size.
    let status = unsafe {
        SetupDiGetDeviceInterfaceDetailW(set.0, &first, None, 0, Some(&mut required), None)
    };
    if !status.is_err_and(|error| error.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult())
        || !(size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32..=65_536).contains(&required)
    {
        return Err(Failure::DriverAccess);
    }
    let mut buffer = vec![0u64; (required as usize).div_ceil(size_of::<u64>())];
    let detail = buffer
        .as_mut_ptr()
        .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
    // SAFETY: The aligned buffer is writable through its declared length.
    unsafe {
        (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        SetupDiGetDeviceInterfaceDetailW(set.0, &first, Some(detail), required, None, None)
    }
    .map_err(|_| Failure::DriverAccess)?;
    let path_offset = offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
    // SAFETY: The u16 slice begins at the DevicePath field and is bounded by
    // the successfully populated, aligned detail buffer.
    let path = unsafe {
        std::slice::from_raw_parts(
            buffer.as_ptr().cast::<u8>().add(path_offset).cast::<u16>(),
            (required as usize - path_offset) / size_of::<u16>(),
        )
    };
    let end = path
        .iter()
        .position(|unit| *unit == 0)
        .filter(|end| *end > 0)
        .ok_or(Failure::DriverAccess)?;
    Ok(path[..=end].to_vec())
}

fn interface_data() -> SP_DEVICE_INTERFACE_DATA {
    SP_DEVICE_INTERFACE_DATA {
        cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
        ..Default::default()
    }
}

/// Compare the PnP instance behind two device-interface classes instead of
/// depending on a friendly name or a mutable GDI alias.
pub(super) fn interface_instance(terminated_path: &[u16]) -> Option<String> {
    if terminated_path.last() != Some(&0) {
        return None;
    }
    // SAFETY: Both optional parameters are omitted for the local device set.
    let set = DeviceSet(unsafe { SetupDiCreateDeviceInfoList(None, None) }.ok()?);
    let mut interface = interface_data();
    // SAFETY: The path is terminated and the typed output reports its size.
    unsafe {
        SetupDiOpenDeviceInterfaceW(
            set.0,
            PCWSTR(terminated_path.as_ptr()),
            0,
            Some(&mut interface),
        )
    }
    .ok()?;
    let mut device = SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    };
    // SAFETY: When the optional detail buffer is absent SetupAPI returns
    // ERROR_INSUFFICIENT_BUFFER and still fills the associated device info.
    let status = unsafe {
        SetupDiGetDeviceInterfaceDetailW(set.0, &interface, None, 0, None, Some(&mut device))
    };
    if status.is_err_and(|error| error.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult()) {
        return None;
    }
    let mut buffer = [0u16; 512];
    // SAFETY: SetupAPI receives the writable buffer and populated device info.
    unsafe { SetupDiGetDeviceInstanceIdW(set.0, &device, Some(&mut buffer), None) }.ok()?;
    let end = buffer.iter().position(|unit| *unit == 0)?;
    String::from_utf16(&buffer[..end])
        .ok()
        .map(|value| value.to_ascii_uppercase())
}

struct DeviceSet(HDEVINFO);

impl Drop for DeviceSet {
    fn drop(&mut self) {
        // SAFETY: This guard owns the information set created by SetupAPI.
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apollo_monitor_identity_is_independent_of_the_owned_lease() {
        let mode = Mode {
            width: 1920,
            height: 1080,
            refresh_millihz: 59940,
        };
        let first = LeaseIds {
            id: MIN_LEASE_ID + 1,
            display: 793,
            owner_capability: [7; 32],
        };
        let second = LeaseIds {
            id: MIN_LEASE_ID + 2,
            owner_capability: [9; 32],
            ..first
        };
        let stable = Driver::create_request(first, mode, Some("Phone – monitor"));
        let repeated = Driver::create_request(second, mode, Some("Phone – monitor"));
        assert_eq!(read32(&stable, 88), 0);
        assert_eq!(read64(&stable, 24), 793);
        assert_eq!(&stable[56..72], b"Phone ? monitor\0");
        assert_eq!(&stable[24..96], &repeated[24..96]);
        assert_ne!(&stable[16..24], &repeated[16..24]);
        assert_ne!(&stable[96..], &repeated[96..]);
        let regular = Driver::create_request(first, mode, None);
        assert_eq!(read32(&regular, 88), 1);
        assert_eq!(&regular[56..80], b"Vibeshine Virtual Screen");
    }

    #[test]
    fn sunshine_virtual_driver_protocol_read_only() {
        // Wine and unconfigured Windows machines should safely stop at
        // discovery. Installed-driver access must confirm the exact ABI.
        match Driver::open(false) {
            Ok(driver) => {
                assert!(driver.state().is_ok());
                println!("Installed Sunshine virtual display driver ABI confirmed");
            }
            Err(Failure::Unavailable) => println!("Sunshine virtual display interface absent"),
            Err(cause) => panic!("{cause}"),
        }
    }
}
