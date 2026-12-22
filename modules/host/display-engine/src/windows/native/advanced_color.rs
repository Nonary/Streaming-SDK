//! Windows HDR settings for a verified, session-owned indirect display.

use super::header;
use std::{fmt, mem::size_of};
use vibeshine_sdk::logging::{FailureAction, Logger, Warning};
use windows::Win32::{
    Devices::Display::*,
    Foundation::{
        ERROR_CALL_NOT_IMPLEMENTED, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER,
        ERROR_NOT_SUPPORTED, ERROR_SUCCESS, LUID, WIN32_ERROR,
    },
    Graphics::Gdi::DISPLAYCONFIG_COLOR_ENCODING,
};

// Windows 11 packets defined in wingdi.h after the version in windows 0.62.
const GET_ADVANCED_COLOR_INFO_2: DISPLAYCONFIG_DEVICE_INFO_TYPE =
    DISPLAYCONFIG_DEVICE_INFO_TYPE(15);
const SET_HDR_STATE: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(16);
const HDR_LIMITED_BY_POLICY: u32 = 1 << 3;
const HDR_SUPPORTED: u32 = 1 << 4;
const HDR_USER_ENABLED: u32 = 1 << 5;
const ADVANCED_COLOR_SUPPORTED: u32 = 1;
const ADVANCED_COLOR_ENABLED: u32 = 1 << 1;
const ADVANCED_COLOR_FORCE_DISABLED: u32 = 1 << 3;

#[repr(C)]
#[derive(Default)]
struct AdvancedColorInfo2 {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    flags: u32,
    color_encoding: DISPLAYCONFIG_COLOR_ENCODING,
    bits_per_color_channel: u32,
    active_color_mode: u32,
}

#[repr(C)]
struct SetColorState {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    enable: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in super::super) enum HdrFailure {
    Target,
    Unsupported,
    Query(u32),
    Set(u32),
}

impl fmt::Display for HdrFailure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Target => {
                out.write_str("Windows could not verify the exact active indirect display")
            }
            Self::Unsupported => out.write_str(
                "The HDR setting is unavailable for this display or limited by Windows policy",
            ),
            Self::Query(code) => write!(
                out,
                "Windows could not query the owned display's HDR policy (Win32 error {code})"
            ),
            Self::Set(code) => write!(
                out,
                "Windows did not accept the requested HDR setting for the owned display (Win32 error {code})"
            ),
        }
    }
}

impl std::error::Error for HdrFailure {}

#[derive(Clone, Copy)]
struct Target {
    adapter: LUID,
    id: u32,
}

impl Target {
    fn header(
        self,
        kind: DISPLAYCONFIG_DEVICE_INFO_TYPE,
        size: usize,
    ) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
        header(kind, self.adapter, self.id, size)
    }
}

pub(in super::super) fn enable_hdr(
    adapter: LUID,
    id: u32,
    logger: &Logger,
    verify: impl Fn() -> bool,
) -> Result<(), HdrFailure> {
    let target = Target { adapter, id };
    if !verify() {
        return Err(HdrFailure::Target);
    }
    let mut current = AdvancedColorInfo2 {
        header: target.header(GET_ADVANCED_COLOR_INFO_2, size_of::<AdvancedColorInfo2>()),
        ..Default::default()
    };
    // SAFETY: the tagged header starts the complete writable Win32 query packet.
    let status = WIN32_ERROR(unsafe { DisplayConfigGetDeviceInfo(&raw mut current.header) } as u32);
    let (set, configured) = match status {
        ERROR_SUCCESS => {
            if current.flags & HDR_SUPPORTED == 0 || current.flags & HDR_LIMITED_BY_POLICY != 0 {
                return Err(HdrFailure::Unsupported);
            }
            (SET_HDR_STATE, current.flags & HDR_USER_ENABLED != 0)
        }
        ERROR_INVALID_FUNCTION
        | ERROR_INVALID_PARAMETER
        | ERROR_NOT_SUPPORTED
        | ERROR_CALL_NOT_IMPLEMENTED => {
            let legacy = legacy_request(target)?;
            let _ = logger.record_warning(
                Warning::new(
                    "The Windows HDR-specific setting is unavailable",
                    "Windows did not expose the HDR-only policy query for the exact owned display",
                    "The request will use the legacy Advanced Color setting on the owned display. Capture still verifies actual HDR mode.",
                )
                .for_operation("display_engine.windows.virtual_display.hdr", FailureAction::UseFallback),
            );
            legacy
        }
        status => return Err(HdrFailure::Query(status.0)),
    };
    if !verify() {
        return Err(HdrFailure::Target);
    }
    if configured {
        return Ok(());
    }
    let request = SetColorState {
        header: target.header(set, size_of::<SetColorState>()),
        enable: 1,
    };
    // SAFETY: both setters take this packet with only the low flag bit assigned.
    // The target identity was verified in the current inventory immediately above.
    let status =
        WIN32_ERROR(unsafe { DisplayConfigSetDeviceInfo(&raw const request.header) } as u32);
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(HdrFailure::Set(status.0))
    }
}

fn legacy_request(target: Target) -> Result<(DISPLAYCONFIG_DEVICE_INFO_TYPE, bool), HdrFailure> {
    let mut current = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
        header: target.header(
            DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
            size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>(),
        ),
        ..Default::default()
    };
    // SAFETY: the tagged header is followed by the rest of the writable Win32 packet.
    let status = WIN32_ERROR(unsafe { DisplayConfigGetDeviceInfo(&raw mut current.header) } as u32);
    if status != ERROR_SUCCESS {
        return Err(HdrFailure::Query(status.0));
    }
    // SAFETY: the value member is the same storage Windows populated with bitfields.
    let flags = unsafe { current.Anonymous.value };
    if flags & ADVANCED_COLOR_SUPPORTED == 0 || flags & ADVANCED_COLOR_FORCE_DISABLED != 0 {
        return Err(HdrFailure::Unsupported);
    }
    Ok((
        DISPLAYCONFIG_DEVICE_INFO_SET_ADVANCED_COLOR_STATE,
        flags & ADVANCED_COLOR_ENABLED != 0,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_setting_packet_matches_windows_layout() {
        assert_eq!(size_of::<AdvancedColorInfo2>(), 36);
        assert_eq!(size_of::<SetColorState>(), 24);
        assert_eq!(
            size_of::<SetColorState>(),
            size_of::<DISPLAYCONFIG_SET_ADVANCED_COLOR_STATE>(),
        );
        assert_eq!(std::mem::offset_of!(SetColorState, enable), 20);
    }

    #[test]
    fn hdr_setting_requires_a_live_verified_target_before_query() {
        let logger = Logger::stderr("display-engine-test");
        assert_eq!(
            enable_hdr(LUID::default(), u32::MAX, &logger, || false),
            Err(HdrFailure::Target),
        );
    }
}
