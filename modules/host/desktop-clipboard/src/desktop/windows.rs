//! Native Unicode clipboard for an interactive Windows host.
#![allow(unsafe_code)]
use super::Desktop;
use crate::{Clipboard, TEXT_LIMIT, TextAction};
use std::{
    io,
    ptr::{null, null_mut},
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use vibeshine_sdk::stream::ProviderResult;
use windows_sys::Win32::{
    Foundation::{GlobalFree, HWND},
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
            OpenClipboard, SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Ole::CF_UNICODETEXT,
        StationsAndDesktops::{
            GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
        },
    },
    UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE, WSF_VISIBLE},
};

const TEXT: u32 = CF_UNICODETEXT as u32;

impl Clipboard for Desktop {
    fn available(&self) -> bool {
        let mut flags = USEROBJECTFLAGS::default();
        // SAFETY: The process owns the station. The output points to the
        // required sized, writable flags structure for this synchronous call.
        unsafe {
            GetUserObjectInformationW(
                GetProcessWindowStation(),
                UOI_FLAGS,
                (&mut flags as *mut USEROBJECTFLAGS).cast(),
                size_of::<USEROBJECTFLAGS>() as u32,
                null_mut(),
            ) != 0
                && flags.dwFlags & WSF_VISIBLE as u32 != 0
        }
    }

    fn transfer(&self, action: TextAction<'_>) -> ProviderResult<String> {
        if !self.available() {
            return Err("No interactive window station".into());
        }
        match action {
            TextAction::Read => {
                // A delayed-rendering owner may stop responding. Never block
                // the listener on it or accumulate outstanding reads.
                static READING: Mutex<()> = Mutex::new(());
                let (tx, rx) = mpsc::sync_channel(1);
                thread::Builder::new()
                    .name("client-clipboard".into())
                    .spawn(move || {
                        let Ok(_guard) = READING.try_lock() else {
                            return;
                        };
                        let _ = tx.send(Opened::open().and_then(|clipboard| clipboard.read()));
                    })?;
                rx.recv_timeout(Duration::from_secs(2))?
            }
            TextAction::Write(text) if text.len() <= TEXT_LIMIT && !text.contains('\0') => {
                Opened::open()?.write(text)?;
                Ok(String::new())
            }
            TextAction::Write(_) => Err("Invalid clipboard data".into()),
        }
    }
}

struct Opened(HWND);
impl Opened {
    fn open() -> ProviderResult<Self> {
        // SAFETY: A message-only system STATIC window is a real, thread-local
        // owner. OpenClipboard(NULL) cannot own data after EmptyClipboard.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                windows_sys::w!("STATIC"),
                null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                null_mut(),
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < deadline {
            // SAFETY: hwnd is live and belongs to this thread.
            if unsafe { OpenClipboard(hwnd) } != 0 {
                return Ok(Self(hwnd));
            }
            thread::sleep(Duration::from_millis(5));
        }
        // SAFETY: The window was not transferred to an Opened instance.
        unsafe {
            DestroyWindow(hwnd);
        }
        Err("Clipboard is busy".into())
    }

    fn write(&self, text: &str) -> io::Result<()> {
        let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
        // SAFETY: The movable allocation is sized to the entire terminated
        // string. Ownership transfers only after a successful SetClipboardData.
        unsafe {
            let mem = GlobalAlloc(GMEM_MOVEABLE, size_of_val(&*wide));
            if mem.is_null() {
                return Err(io::Error::last_os_error());
            }
            let data = GlobalLock(mem);
            if !data.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), data.cast(), wide.len());
                GlobalUnlock(mem);
                if EmptyClipboard() != 0 && !SetClipboardData(TEXT, mem).is_null() {
                    return Ok(());
                }
            }
            let error = io::Error::last_os_error();
            GlobalFree(mem);
            Err(error)
        }
    }

    fn read(&self) -> ProviderResult<String> {
        // SAFETY: The clipboard stays open on this thread. No clipboard-owned
        // pointer escapes the lock. A missing terminator cannot extend the read
        // past the allocation or the maximum UTF-16 size of an accepted reply.
        let copied = unsafe {
            if IsClipboardFormatAvailable(TEXT) == 0 {
                return Ok(String::new());
            }
            let mem = GetClipboardData(TEXT);
            if mem.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            let count = (GlobalSize(mem) / size_of::<u16>()).min(TEXT_LIMIT + 1);
            let data = GlobalLock(mem);
            if data.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            let wide = std::slice::from_raw_parts(data.cast::<u16>(), count);
            let copy = wide
                .iter()
                .position(|c| *c == 0)
                .map(|n| wide[..n].to_vec());
            GlobalUnlock(mem);
            copy.ok_or("Invalid clipboard text")?
        };
        let text = String::from_utf16(&copied)?;
        if text.len() > TEXT_LIMIT {
            return Err("Clipboard text too long".into());
        }
        Ok(text)
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        // SAFETY: Close the matching open on its original thread before
        // releasing the transient clipboard owner.
        unsafe {
            CloseClipboard();
            DestroyWindow(self.0);
        }
    }
}
