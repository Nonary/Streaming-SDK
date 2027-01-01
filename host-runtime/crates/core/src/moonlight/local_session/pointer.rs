//! SDL drops Windows cursor positioning in raw mouse mode. Give only this
//! launcher the outer mode and most recent absolute point so it can restore
//! that first move when leaving raw mode. Retain it across control resumes.
use data_encoding::HEXLOWER;
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::atomic::{AtomicU64, Ordering},
};
use streaming_host_sdk::logging::Logger;
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError, INVALID_HANDLE_VALUE},
    System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
        PAGE_READWRITE, UnmapViewOfFile,
    },
};

pub(in crate::moonlight) struct PointerMode {
    // Keep the named section open for subsequent viewers under this grant.
    _handle: OwnedHandle,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

// SAFETY: the mapped word has no thread affinity. Arc keeps its view alive
// and all accesses (including the client's read-only view) use AtomicU64.
unsafe impl Send for PointerMode {}
unsafe impl Sync for PointerMode {}

impl std::fmt::Debug for PointerMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PointerMode")
    }
}

impl PointerMode {
    pub(super) fn new(leaf: &[u8], logger: &Logger) -> Option<Self> {
        let id = HEXLOWER.encode(&super::super::certificate_id(leaf)[..8]);
        let name: Vec<_> = format!("Local\\Streaming.Pointer.v1.{id}\0")
            .encode_utf16()
            .collect();
        // SAFETY: NUL-terminated name, default security, non-inheritable.
        // The new paging-file-backed section starts zeroed (relative).
        let raw = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                8,
                name.as_ptr(),
            )
        };
        if !raw.is_null() {
            let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            // SAFETY: CreateFileMappingW transferred one handle to us.
            let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
            if !existing {
                // SAFETY: this section has eight bytes and permits writing.
                let view =
                    unsafe { MapViewOfFile(handle.as_raw_handle(), FILE_MAP_WRITE, 0, 0, 8) };
                if !view.Value.is_null() {
                    return Some(Self {
                        _handle: handle,
                        view,
                    });
                }
            }
        }
        let _ = logger.log_warning(
            "Launcher mouse mode unavailable",
            "Windows could not map a unique pointer hint for this launcher",
            "The local viewer keeps its configured mouse mode",
        );
        None
    }

    pub(in crate::moonlight) fn set(&self, point: Option<(u16, u16)>) {
        // v1: zero for relative, bit 32 plus two normalized u16s for absolute.
        let word = point.map_or(0, |(x, y)| (1 << 32) | (u64::from(x) << 16) | u64::from(y));
        // SAFETY: a page-aligned eight-byte view lives as long as self.
        unsafe { &*self.view.Value.cast::<AtomicU64>() }.store(word, Ordering::Release);
    }
}

impl Drop for PointerMode {
    fn drop(&mut self) {
        // SAFETY: this is the last owner of the writable mapping.
        unsafe { UnmapViewOfFile(self.view) };
    }
}

#[test]
fn launcher_pointer_views_are_independent_and_reject_duplicate_creation() {
    let logger = Logger::new(|_| Ok(()));
    let first = PointerMode::new(b"pointer-test-a", &logger).unwrap();
    let second = PointerMode::new(b"pointer-test-b", &logger).unwrap();
    assert!(PointerMode::new(b"pointer-test-a", &logger).is_none());
    // SAFETY: read the live shared section with the same width as its sole writer.
    let read =
        |m: &PointerMode| unsafe { &*m.view.Value.cast::<AtomicU64>() }.load(Ordering::Acquire);
    first.set(Some((0, 0)));
    assert_eq!(read(&first), 1 << 32);
    assert_eq!(read(&second), 0);
    first.set(Some((65535, 32768)));
    assert_eq!(read(&first), 0x1_ffff_8000);
    first.set(None);
    assert_eq!(read(&first), 0);
    drop(first);
    assert!(PointerMode::new(b"pointer-test-a", &logger).is_some());
}
