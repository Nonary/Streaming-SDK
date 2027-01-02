//! Per-connection Windows synthetic pointer devices. Resolve the optional
//! touch API at runtime so a missing provider cannot break ordinary input.
#![allow(unsafe_code)]
use crate::capture::CaptureOutput;
use crate::client::pointer::{CONTACTS, Contact, Output, Phase};
use std::{io, sync::OnceLock};
use streaming_host_device_output::{Pointer, Request};
use streaming_host_sdk::logging::Logger;
use windows_sys::Win32::{
    System::{
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
        StationsAndDesktops::{CloseDesktop, OpenInputDesktop, SetThreadDesktop},
    },
    UI::{
        Controls::{HSYNTHETICPOINTERDEVICE, POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO},
        WindowsAndMessaging::*,
    },
};

type Create = unsafe extern "system" fn(i32, u32, i32) -> HSYNTHETICPOINTERDEVICE;
type Inject =
    unsafe extern "system" fn(HSYNTHETICPOINTERDEVICE, *const POINTER_TYPE_INFO, u32) -> i32;
type Destroy = unsafe extern "system" fn(HSYNTHETICPOINTERDEVICE);
struct Functions {
    create: Create,
    inject: Inject,
    destroy: Destroy,
}

fn functions() -> Option<&'static Functions> {
    static API: OnceLock<Option<Functions>> = OnceLock::new();
    API.get_or_init(|| {
        // SAFETY: user32 is a statically imported module of this process.
        // The three exact export names and signatures are from WinUser.h.
        unsafe {
            let module = GetModuleHandleW(windows_sys::core::w!("user32.dll"));
            if module.is_null() {
                return None;
            }
            let create = GetProcAddress(module, c"CreateSyntheticPointerDevice".as_ptr().cast())?;
            let inject = GetProcAddress(module, c"InjectSyntheticPointerInput".as_ptr().cast())?;
            let destroy = GetProcAddress(module, c"DestroySyntheticPointerDevice".as_ptr().cast())?;
            type Raw = unsafe extern "system" fn() -> isize;
            Some(Functions {
                create: std::mem::transmute::<Raw, Create>(create),
                inject: std::mem::transmute::<Raw, Inject>(inject),
                destroy: std::mem::transmute::<Raw, Destroy>(destroy),
            })
        }
    })
    .as_ref()
}

pub(super) fn available() -> bool {
    functions().is_some()
}

struct Device {
    // Created, accessed and retired on the same provider helper thread.
    handle: usize,
    api: &'static Functions,
}

impl Device {
    fn open(kind: i32) -> io::Result<Self> {
        let api = functions().ok_or(io::ErrorKind::Unsupported)?;
        let count = if kind == PT_TOUCH { CONTACTS as u32 } else { 1 };
        // SAFETY: the device type and its nonzero maximum contact count agree.
        // Use POINTER_FEEDBACK_DEFAULT (matching Vibepollo) so RDP sessions hide the cursor on touch.
        let handle = unsafe { (api.create)(kind, count, POINTER_FEEDBACK_DEFAULT) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle: handle as usize,
            api,
        })
    }

    fn send(&self, frame: &[POINTER_TYPE_INFO]) -> io::Result<()> {
        // SAFETY: this device owns the live handle and the complete array of
        // correctly tagged touch or pen records remains live through the call.
        if unsafe { (self.api.inject)(self.handle as _, frame.as_ptr(), frame.len() as u32) } != 0 {
            return Ok(());
        }
        // Mirror Vibepollo's single desktop-sync retry on desktop transitions (e.g. UAC).
        if sync_thread_desktop()
            && unsafe { (self.api.inject)(self.handle as _, frame.as_ptr(), frame.len() as u32) }
                != 0
        {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    }
}

fn sync_thread_desktop() -> bool {
    // SAFETY: OpenInputDesktop returns a handle owned by this call and closed before returning.
    unsafe {
        let desktop = OpenInputDesktop(0, 0, 0x01FF);
        if desktop.is_null() {
            return false;
        }
        let ok = SetThreadDesktop(desktop) != 0;
        let _ = CloseDesktop(desktop);
        ok
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: the helper destroys its own successful creation exactly once.
        unsafe { (self.api.destroy)(self.handle as _) }
    }
}

pub(super) struct Desktop {
    logger: Logger,
    monitor: Option<CaptureOutput>,
    converter: Pointer,
    touch: Option<Device>,
    pen: Option<Device>,
}

impl Desktop {
    pub(super) fn new(logger: Logger, monitor: Option<CaptureOutput>) -> Self {
        Self {
            converter: super::converter(&logger),
            logger,
            monitor,
            touch: None,
            pen: None,
        }
    }
    fn bounds(&self) -> io::Result<[i32; 4]> {
        CaptureOutput::pointer_bounds(self.monitor.as_ref(), &self.logger).map_err(io::Error::other)
    }
}

impl Output for Desktop {
    fn position(&mut self, x: u16, y: u16) -> io::Result<()> {
        let mut request = Request::mouse(x, y);
        request.bounds = self.bounds()?;
        let point = super::convert(&mut self.converter, &request, &self.logger)?.point;
        // SAFETY: the position is within the verified output rectangle.
        if unsafe { SetCursorPos(point.x, point.y) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    fn frame(
        &mut self,
        contacts: &[Option<Contact>],
        changed: usize,
        phase: Phase,
    ) -> io::Result<()> {
        let bounds = self.bounds()?;
        let mut records = [POINTER_TYPE_INFO::default(); CONTACTS];
        let mut count = 0;
        for (index, contact) in contacts.iter().enumerate() {
            if let Some(c) = contact {
                let mut request = Request::contact(
                    index,
                    *c,
                    if index == changed { phase } else { Phase::Move },
                );
                request.bounds = bounds;
                records[count] =
                    super::convert(&mut self.converter, &request, &self.logger)?.record;
                count += 1;
            }
        }
        let kind = records[0].r#type;
        let device = if kind == PT_TOUCH {
            &mut self.touch
        } else {
            &mut self.pen
        };
        if device.is_none() {
            *device = Some(Device::open(kind)?);
        }
        device
            .as_ref()
            .expect("initialized pointer")
            .send(&records[..count])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::POINT;

    #[test]
    #[ignore = "moves the cursor and requires an isolated Windows desktop"]
    fn plain_moonlight_absolute_mouse_moves_the_pinned_desktop_cursor() {
        use crate::moonlight::{
            extensions::Bindings,
            input::{InputPacket, decode_for_client},
            tests::{reserve_desktop, sessions_fixture},
        };
        use std::{
            sync::atomic::Ordering,
            time::{Duration, Instant},
        };
        use streaming_host_sdk::lifecycle::ProviderScope;

        let (_db, pairing) = crate::tests::moonlight_pairing_fixture();
        let (sessions, _) = sessions_fixture();
        reserve_desktop(&sessions, &pairing)
            .unwrap_or_else(|_| panic!("launch refused"))
            .sent();
        let client = sessions.lock().as_ref().unwrap().extension.clone().unwrap();
        assert!(!client.client.profile.active);
        client.connected.store(true, Ordering::Release);
        let logger = Logger::stderr("absolute-mouse-test");
        let selected = CaptureOutput::select(None, &logger).unwrap();
        let bounds = CaptureOutput::pointer_bounds(Some(&selected), &logger).unwrap();
        *client.pointers.output.lock().unwrap() = Some(selected);
        let mut bindings = Bindings::default();
        bindings.client = Some(client.clone());
        let mut scope = ProviderScope::new(logger.clone());
        let _hooks = bindings.input(&scope.context(), None);
        scope.started();
        for (x, y) in [(1, 2), (3, 1)] {
            let packet = [0, 0, 0, 14, 5, 0, 0, 0, 0, x, 0, y, 0, 0, 0, 4, 0, 4];
            let InputPacket::Direct(event) = decode_for_client(&packet, Some(&client)) else {
                panic!("absolute position was not routed");
            };
            client.pointers.submit(&client, event, &logger);
            let mut request =
                Request::mouse((u16::from(x) * 16384).min(49151), u16::from(y) * 16384);
            request.bounds = bounds;
            let expected = Pointer::default().convert(&request).unwrap().point;
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let mut point = POINT::default();
                // SAFETY: the writable point lives until GetCursorPos returns.
                assert_ne!(unsafe { GetCursorPos(&mut point) }, 0);
                if (point.x, point.y) == (expected.x, expected.y) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "expected ({}, {}), got ({}, {})",
                    expected.x,
                    expected.y,
                    point.x,
                    point.y
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        scope.finish();
    }
}
