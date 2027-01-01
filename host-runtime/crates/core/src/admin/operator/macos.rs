//! Read only a regular root-owned record in Darwin's protected /private/etc.
#![allow(unsafe_code)]
use std::{
    fs::{File, OpenOptions},
    io::Read,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
};

fn protected(file: &File, directory: bool) -> Option<()> {
    let m = file.metadata().ok()?;
    if m.uid() != 0
        || m.mode() & 0o6022 != 0
        || (if directory {
            !m.is_dir()
        } else {
            !m.is_file() || m.nlink() != 1 || m.len() != 212
        })
    {
        return None;
    }
    // Darwin's POSIX mode bits alone do not rule out ACL grants.
    unsafe extern "C" {
        fn acl_get_fd(fd: libc::c_int) -> *mut libc::c_void;
        fn acl_get_entry(
            acl: *mut libc::c_void,
            entry_id: libc::c_int,
            entry: *mut *mut libc::c_void,
        ) -> libc::c_int;
        fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
    }
    // SAFETY: the descriptor remains live, and any returned ACL is freed.
    unsafe {
        let acl = acl_get_fd(file.as_raw_fd());
        if acl.is_null() {
            return (std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT))
                .then_some(());
        }
        let mut entry = std::ptr::null_mut();
        let result = acl_get_entry(acl, 0, &mut entry);
        let error = std::io::Error::last_os_error();
        acl_free(acl);
        (result == -1 && error.raw_os_error() == Some(libc::ENOENT)).then_some(())
    }
}

pub(super) fn read() -> Option<Vec<u8>> {
    let open = |path: &str| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()
    };
    for path in ["/", "/private", "/private/etc"] {
        protected(&open(path)?, true)?;
    }
    let file = open("/private/etc/streaming-host-owner-recovery-v1")?;
    protected(&file, false)?;
    let mut bytes = Vec::new();
    (&file).take(213).read_to_end(&mut bytes).ok()?;
    protected(&file, false)?;
    Some(bytes)
}

#[cfg(test)]
#[test]
fn protected_recovery_directories_and_non_operator_record() {
    for path in ["/", "/private", "/private/etc"] {
        let directory = File::open(path).unwrap();
        assert!(protected(&directory, true).is_some(), "{path}");
    }
    let path = std::env::temp_dir().join(format!("owner-test-{}", std::process::id()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    file.set_len(212).unwrap();
    let accepted = protected(&file, false).is_some();
    std::fs::remove_file(path).unwrap();
    assert!(!accepted);
}
