//! Read the current DXGI adapter descriptions and optional SetupAPI identities.
#![allow(unsafe_code)]

use super::{Adapter, AdapterLuid, Inventory, gate::SingleFlight};
use std::{
    mem::{offset_of, size_of},
    slice,
    sync::{Arc, LazyLock},
    time::Duration,
};
use vibeshine_sdk::{
    encoder::{EncoderError, EncoderErrorKind},
    logging::{FailureAction, Logger},
};
use windows::{
    Win32::{
        Devices::{
            DeviceAndDriverInstallation::{
                HDEVINFO, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
                SP_DEVINFO_DATA, SetupDiCreateDeviceInfoList, SetupDiDestroyDeviceInfoList,
                SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW,
                SetupDiOpenDeviceInterfaceW,
            },
            Display::{
                DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
                DISPLAYCONFIG_DEVICE_INFO_HEADER, DisplayConfigGetDeviceInfo,
            },
        },
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID},
        Graphics::Dxgi::{
            CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIFactory1,
        },
    },
    core::{HRESULT, PCWSTR},
};

struct Devices<'a> {
    set: HDEVINFO,
    logger: &'a Logger,
}

impl Drop for Devices<'_> {
    fn drop(&mut self) {
        // SAFETY: this guard exclusively owns the SetupAPI device information set.
        if unsafe { SetupDiDestroyDeviceInfoList(self.set) }.is_err() {
            EncoderError::new(
                EncoderErrorKind::Failed,
                "SetupAPI could not release the Windows adapter inventory handle",
            )
            .warn_action(
                self.logger,
                "encoder.adapter_inventory",
                FailureAction::Degrade,
                "Windows adapter inventory cleanup reported an error",
                "Encoder selection continues with the adapter identity that was read.",
            );
        }
    }
}

fn terminated_utf16(value: &[u16]) -> Option<&[u16]> {
    let end = value.iter().position(|unit| *unit == 0)?;
    (end != 0).then(|| &value[..end])
}

fn get_pnp_id(luid: LUID, logger: &Logger) -> Option<String> {
    let mut name = DISPLAYCONFIG_ADAPTER_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
            adapterId: luid,
            id: 0,
        },
        ..Default::default()
    };
    // SAFETY: the typed request header includes its owning buffer's exact size.
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != ERROR_SUCCESS.0 as i32 {
        return None;
    }
    terminated_utf16(&name.adapterDevicePath)?;
    // SAFETY: this call creates a new process-owned information set.
    let set = unsafe { SetupDiCreateDeviceInfoList(None, None) }.ok()?;
    let owned = Devices { set, logger };
    let mut interface = SP_DEVICE_INTERFACE_DATA {
        cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
        ..Default::default()
    };
    // SAFETY: DisplayConfig returned a terminated path in the on-stack buffer.
    unsafe {
        SetupDiOpenDeviceInterfaceW(
            owned.set,
            PCWSTR(name.adapterDevicePath.as_ptr()),
            0,
            Some(&mut interface),
        )
    }
    .ok()?;

    let mut size = 0;
    // SAFETY: a null detail buffer queries the required length into a live u32.
    let first = unsafe {
        SetupDiGetDeviceInterfaceDetailW(owned.set, &interface, None, 0, Some(&mut size), None)
    };
    let insufficient = HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0);
    if first.err()?.code() != insufficient
        || size < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32
    {
        return None;
    }

    // SP_DEVICE_INTERFACE_DETAIL_DATA_W starts with a DWORD followed by UTF-16.
    // Use DWORD storage to meet its ABI alignment and cap all reads to its
    // reported byte length rather than the last allocation word's padding.
    let words = (size as usize).div_ceil(size_of::<u32>());
    let mut storage = Vec::<u32>::new();
    storage.try_reserve_exact(words).ok()?;
    storage.resize(words, 0);
    let detail: *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W = storage.as_mut_ptr().cast();
    let mut device = SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    };
    // SAFETY: the buffer is aligned, live for all size bytes, and starts with
    // the version required by SetupAPI on the target architecture.
    unsafe {
        std::ptr::addr_of_mut!((*detail).cbSize)
            .write_unaligned(size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32);
        SetupDiGetDeviceInterfaceDetailW(
            owned.set,
            &interface,
            Some(detail),
            size,
            None,
            Some(&mut device),
        )
    }
    .ok()?;
    let path_offset = offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
    let path_units = (size as usize - path_offset) / size_of::<u16>();
    // SAFETY: path_offset is the ABI's UTF-16 member and path_units excludes
    // the detail header and any rounded allocation padding.
    terminated_utf16(unsafe {
        slice::from_raw_parts(
            storage.as_ptr().cast::<u8>().add(path_offset).cast::<u16>(),
            path_units,
        )
    })?;

    let mut chars = 0;
    // SAFETY: the null instance ID buffer requests its length from the same device set.
    let first = unsafe { SetupDiGetDeviceInstanceIdW(owned.set, &device, None, Some(&mut chars)) };
    if first.err()?.code() != insufficient || chars < 2 {
        return None;
    }
    let mut id = Vec::<u16>::new();
    id.try_reserve_exact(chars as usize).ok()?;
    id.resize(chars as usize, 0);
    // SAFETY: the UTF-16 buffer is writable for the queried number of characters.
    unsafe { SetupDiGetDeviceInstanceIdW(owned.set, &device, Some(&mut id), None) }.ok()?;
    String::from_utf16(terminated_utf16(&id)?).ok()
}

pub(super) fn read(read_pnp: bool, logger: &Logger) -> Inventory {
    static LOOKUP: LazyLock<Arc<SingleFlight>> = LazyLock::new(SingleFlight::new);
    let incomplete = || Inventory {
        rows: Vec::new(),
        complete: false,
    };
    let logger = logger.clone();
    // The worker owns all read-only Windows handles. A driver query that stalls
    // leaves the inventory incomplete while the trusted caller can continue.
    // Keep the gate held until that worker actually returns, so repeated
    // admissions cannot accumulate abandoned threads and driver handles.
    LOOKUP
        .run(Duration::from_secs(5), move || enumerate(read_pnp, &logger))
        .unwrap_or_else(|_| incomplete())
}

fn enumerate(read_pnp: bool, logger: &Logger) -> Inventory {
    let mut inventory = Inventory {
        rows: Vec::new(),
        complete: true,
    };
    // SAFETY: DXGI returns an owning interface for a current adapter snapshot.
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        inventory.complete = false;
        return inventory;
    };
    for index in 0.. {
        // SAFETY: enumeration returns an owning adapter or an HRESULT.
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(_) => {
                inventory.complete = false;
                break;
            }
        };
        // SAFETY: the typed adapter owns its DXGI description.
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            inventory.complete = false;
            continue;
        };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let luid = desc.AdapterLuid;
        inventory.rows.push(Adapter {
            luid: AdapterLuid::new(luid.HighPart as u32, luid.LowPart),
            description: terminated_utf16(&desc.Description)
                .and_then(|name| String::from_utf16(name).ok()),
            pnp_id: if read_pnp {
                get_pnp_id(luid, logger)
            } else {
                None
            },
        });
    }
    inventory
}
