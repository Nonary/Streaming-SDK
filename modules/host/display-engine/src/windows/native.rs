// Keep Win32 FFI and DEVMODE unions behind the display engine's safe backend.
#![allow(unsafe_code)]

mod advanced_color;
pub(super) use advanced_color::enable_hdr;

use super::{Backend, DesktopMode, DesktopOutput, Failure, Snapshot, Topology};
use crate::Mode;
use std::mem::size_of;
use windows::{
    Win32::{
        Devices::Display::*,
        Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID},
        Graphics::Gdi::*,
    },
    core::PCWSTR,
};

#[derive(Clone, Copy)]
pub(super) struct Native;

impl Backend for Native {
    fn topology_resource(&self) -> Option<&str> {
        Some(super::TOPOLOGY_RESOURCE)
    }

    fn topology(&self) -> Result<Topology, Failure> {
        let paths = active_paths()?;
        let mut physical = Vec::new();
        for path in &paths {
            if !path.targetInfo.targetAvailable.as_bool()
                || !is_physical(path.targetInfo.outputTechnology)
                || paths
                    .iter()
                    .filter(|peer| {
                        peer.sourceInfo.adapterId == path.sourceInfo.adapterId
                            && peer.sourceInfo.id == path.sourceInfo.id
                    })
                    .count()
                    != 1
            {
                continue;
            }
            if let Some(snapshot) = snapshot(path) {
                physical.push(snapshot);
            }
        }
        let ambiguous = physical
            .iter()
            .filter(|snapshot| {
                physical
                    .iter()
                    .filter(|peer| peer.output.device_name == snapshot.output.device_name)
                    .count()
                    != 1
            })
            .map(|snapshot| snapshot.output.device_name.clone())
            .collect::<Vec<_>>();
        physical.retain(|snapshot| !ambiguous.contains(&snapshot.output.device_name));
        Ok(Topology {
            physical,
            active_paths: paths.len(),
        })
    }

    fn candidates(&self, name: &str) -> Result<Vec<DesktopMode>, Failure> {
        let name = wide_name(name);
        let mut modes = Vec::new();
        // The zero-indexed call initializes the enumerator cache for this name.
        for index in 0..4096 {
            let Some(mode) = read_mode(&name, ENUM_DISPLAY_SETTINGS_MODE(index)) else {
                return Ok(modes);
            };
            modes.push(mode);
        }
        Err(Failure::ModeUnavailable)
    }

    fn test(&self, name: &str, mode: DesktopMode, resize: bool) -> Result<(), Failure> {
        change(name, mode, resize, CDS_TEST)
    }

    fn apply(&self, name: &str, mode: DesktopMode, resize: bool) -> Result<(), Failure> {
        change(name, mode, resize, CDS_FULLSCREEN)
    }
}

fn active_paths() -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, Failure> {
    // Hotplug can resize the arrays between the size query and the read.
    for _ in 0..4 {
        let mut path_count = 0;
        let mut mode_count = 0;
        // SAFETY: Both pointers reference writable counts for this call.
        if unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        } != ERROR_SUCCESS
        {
            return Err(Failure::Topology);
        }
        // Reject implausible driver counts before allocating the output buffers.
        if path_count > 1024 || mode_count > 4096 {
            return Err(Failure::Topology);
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: Each initialized array covers the supplied capacity. With
        // QDC_ONLY_ACTIVE_PATHS no current-topology ID output is required.
        let status = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        match status {
            ERROR_SUCCESS => {
                paths.truncate(path_count as usize);
                return Ok(paths);
            }
            ERROR_INSUFFICIENT_BUFFER => {}
            _ => return Err(Failure::Topology),
        }
    }
    Err(Failure::Topology)
}

fn snapshot(path: &DISPLAYCONFIG_PATH_INFO) -> Option<Snapshot> {
    let source_id = path.sourceInfo;
    let target_id = path.targetInfo;
    let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: header(
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            source_id.adapterId,
            source_id.id,
            size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(),
        ),
        ..Default::default()
    };
    let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: header(
            DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            target_id.adapterId,
            target_id.id,
            size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>(),
        ),
        ..Default::default()
    };
    // SAFETY: Both headers start their repr(C) buffers. The operation tags and
    // sizes describe the full, writable containing structs.
    if unsafe { DisplayConfigGetDeviceInfo(&raw mut source.header) } != 0
        || unsafe { DisplayConfigGetDeviceInfo(&raw mut target.header) } != 0
        || !is_physical(target.outputTechnology)
    {
        return None;
    }
    let name = read_string(&source.viewGdiDeviceName)?.to_ascii_uppercase();
    let suffix = name.strip_prefix(r"\\.\DISPLAY")?;
    if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let monitor_path = read_string(&target.monitorDevicePath)?.to_ascii_uppercase();
    if !monitor_path.starts_with(r"\\?\DISPLAY#") {
        return None;
    }
    let mode = read_mode(&wide_name(&name), ENUM_CURRENT_SETTINGS)?;
    if mode.width == 0 || mode.height == 0 {
        return None;
    }
    let rate = target_id.refreshRate;
    let refresh_millihz = match (rate.Numerator, rate.Denominator) {
        (0, _) | (_, 0) if mode.hz > 1 => mode.hz.checked_mul(1000)?,
        (0, _) | (_, 0) => return None,
        (numerator, denominator) => {
            let denominator = u64::from(denominator);
            u32::try_from((u64::from(numerator) * 1000 + denominator / 2) / denominator).ok()?
        }
    };
    Some(Snapshot {
        output: DesktopOutput {
            device_name: name,
            mode: Mode {
                width: mode.width,
                height: mode.height,
                refresh_millihz,
            },
            left: mode.left,
            top: mode.top,
        },
        identity: format!(
            "{}:{}:{}:{}:{}:{}:{}",
            source_id.adapterId.HighPart,
            source_id.adapterId.LowPart,
            source_id.id,
            target_id.adapterId.HighPart,
            target_id.adapterId.LowPart,
            target_id.id,
            monitor_path,
        ),
        monitor_path,
        desktop_mode: mode,
    })
}

fn header(
    kind: DISPLAYCONFIG_DEVICE_INFO_TYPE,
    adapter: LUID,
    id: u32,
    size: usize,
) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: size as u32,
        adapterId: adapter,
        id,
    }
}

fn is_physical(technology: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY) -> bool {
    matches!(
        technology,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
            | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HD15
            | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DVI
            | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI
            | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
            | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL
            | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
            | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_USB_TUNNEL
            | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EXTERNAL
            | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED
    )
}

fn read_string(buffer: &[u16]) -> Option<String> {
    let end = buffer.iter().position(|&unit| unit == 0)?;
    String::from_utf16(&buffer[..end]).ok()
}

fn wide_name(name: &str) -> Vec<u16> {
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

fn read_mode(name: &[u16], index: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DesktopMode> {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: The name comes from wide_name and is null-terminated. DEVMODEW
    // provides dmSize initialized bytes with no driver-extra buffer.
    if !unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(name.as_ptr()),
            index,
            &mut mode,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    }
    .as_bool()
    {
        return None;
    }
    // SAFETY: Display settings populate the display members of these unions.
    // The buffers are zero-initialized if the driver omits optional members.
    let layout = unsafe { mode.Anonymous1.Anonymous2 };
    let flags = unsafe { mode.Anonymous2.dmDisplayFlags };
    Some(DesktopMode {
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
        hz: mode.dmDisplayFrequency,
        left: layout.dmPosition.x,
        top: layout.dmPosition.y,
        bits_per_pixel: mode.dmBitsPerPel,
        orientation: layout.dmDisplayOrientation.0,
        fixed_output: layout.dmDisplayFixedOutput.0,
        flags,
    })
}

fn change(name: &str, mode: DesktopMode, resize: bool, flags: CDS_TYPE) -> Result<(), Failure> {
    let name = wide_name(name);
    let mut fields = DM_DISPLAYFREQUENCY;
    if resize {
        fields |= DM_PELSWIDTH | DM_PELSHEIGHT;
    }
    let settings = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmFields: fields,
        dmPelsWidth: mode.width,
        dmPelsHeight: mode.height,
        dmDisplayFrequency: mode.hz,
        ..Default::default()
    };
    // SAFETY: The device name is non-null and null-terminated and the settings
    // buffer has the specified size. The test and temporary-apply flags do not
    // persist settings. Position and topology are absent from dmFields.
    let status = unsafe {
        ChangeDisplaySettingsExW(PCWSTR(name.as_ptr()), Some(&settings), None, flags, None)
    };
    if status == DISP_CHANGE_SUCCESSFUL {
        Ok(())
    } else {
        Err(Failure::ModeRejected)
    }
}
