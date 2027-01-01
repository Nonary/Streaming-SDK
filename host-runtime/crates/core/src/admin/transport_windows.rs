//! A capability-free AppContainer. The process receives exactly two private
//! pipe ends. No network capability, device, parent token or desktop handle.
#![allow(unsafe_code)]
use super::*;
use std::{
    fs::{File, OpenOptions},
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr::{null, null_mut},
    sync::{Arc, mpsc},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation},
    Security::{
        FreeSid, GetTokenInformation, Isolation::DeriveAppContainerSidFromAppContainerName,
        SECURITY_CAPABILITIES, TOKEN_QUERY, TokenIsAppContainer,
    },
    System::{Pipes::CreatePipe, Threading::*},
};
pub(super) struct Pipe {
    input: File,
    output: File,
}
impl Read for Pipe {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.input.read(b)
    }
}
impl Write for Pipe {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.output.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
struct Process(Arc<OwnedHandle>);
impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: process is pinned until the wait completes.
        unsafe {
            TerminateProcess(self.0.as_raw_handle(), 1);
            WaitForSingleObject(self.0.as_raw_handle(), 2000);
        }
    }
}
pub(super) struct Worker {
    pub(super) pipe: Pipe,
    _process: Process,
    _stop: mpsc::Sender<()>,
    _image: Image,
}
fn pair(input: bool) -> io::Result<(File, File)> {
    let (mut r, mut w) = (null_mut(), null_mut());
    // SAFETY: fresh handles are directly transferred to owning Files.
    unsafe {
        if CreatePipe(&mut r, &mut w, null(), 65536) == 0 {
            return Err(io::Error::last_os_error());
        }
        let (r, w) = (File::from_raw_handle(r), File::from_raw_handle(w));
        let (child, host) = if input { (r, w) } else { (w, r) };
        if SetHandleInformation(
            child.as_raw_handle(),
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok((child, host))
    }
}
struct Sid(*mut std::ffi::c_void);
impl Drop for Sid {
    fn drop(&mut self) {
        unsafe {
            FreeSid(self.0);
        }
    }
}
struct List(Vec<usize>);
impl Drop for List {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.0.as_mut_ptr().cast());
        }
    }
}
impl List {
    fn add<T>(&mut self, kind: u32, v: &T) -> io::Result<()> {
        // SAFETY: the caller keeps the supplied attributes alive until spawn.
        if unsafe {
            UpdateProcThreadAttribute(
                self.0.as_mut_ptr().cast(),
                0,
                kind as usize,
                (v as *const T).cast(),
                size_of_val(v),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
fn verify_container(process: HANDLE, expected: &Sid) -> io::Result<()> {
    let mut raw = null_mut();
    // SAFETY: read the kernel-assigned primary token before running any code.
    unsafe {
        if OpenProcessToken(process, TOKEN_QUERY, &mut raw) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(raw);
        let mut value = 0u32;
        let mut bytes = 0;
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenIsAppContainer,
            (&raw mut value).cast(),
            4,
            &mut bytes,
        ) == 0
            || bytes != 4
            || value != 1
        {
            return Err(invalid());
        }
        use windows_sys::Win32::Security::{
            EqualSid, TOKEN_APPCONTAINER_INFORMATION, TokenAppContainerSid, TokenCapabilities,
        };
        let mut info = [0usize; 64];
        let buffer = info.as_mut_ptr().cast();
        let capacity = size_of_val(&info) as u32;
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenAppContainerSid,
            buffer,
            capacity,
            &mut bytes,
        ) == 0
            || bytes < size_of::<TOKEN_APPCONTAINER_INFORMATION>() as u32
        {
            return Err(invalid());
        }
        let assigned = (*buffer.cast::<TOKEN_APPCONTAINER_INFORMATION>()).TokenAppContainer;
        if assigned.is_null()
            || EqualSid(assigned, expected.0) == 0
            || GetTokenInformation(
                token.as_raw_handle(),
                TokenCapabilities,
                buffer,
                capacity,
                &mut bytes,
            ) == 0
            || bytes < 4
            || *buffer.cast::<u32>() != 0
        {
            return Err(invalid());
        }
    }
    Ok(())
}
// Materialize only this generation's embedded executable. The runtime's
// working directory, PATH, downloaded plugins and command line supply no code.
// A fresh protected DACL grants this one container read/execute on the image.
struct Image(std::path::PathBuf);
impl Drop for Image {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0.join("console-transport.exe"));
        let _ = std::fs::remove_dir(&self.0);
    }
}
fn unique() -> io::Result<String> {
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    let mut bytes = [0u8; 16];
    // SAFETY: the system provider fills the entire stack buffer on success.
    if unsafe {
        BCryptGenRandom(
            null_mut(),
            bytes.as_mut_ptr(),
            16,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    } != 0
    {
        return Err(invalid());
    }
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}
fn stage(sid: &Sid, bytes: &[u8]) -> io::Result<Image> {
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            },
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::CreateDirectoryW,
    };
    let parent = std::env::temp_dir().canonicalize()?;
    if !matches!(parent.components().next(),Some(std::path::Component::Prefix(p)) if matches!(p.kind(),std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
    {
        return Err(invalid());
    }
    let dir = parent.join(format!("Streaming.Console.{}", unique()?));
    let name: Vec<_> = dir.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: conversion allocates a NUL-terminated SID string and a
    // self-relative descriptor. Both are released with LocalFree.
    unsafe {
        let mut raw = null_mut();
        if ConvertSidToStringSidW(sid.0, &mut raw) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut len = 0;
        while *raw.add(len) != 0 {
            len += 1;
        }
        let value = String::from_utf16(std::slice::from_raw_parts(raw, len));
        LocalFree(raw.cast());
        let acl: Vec<_> = format!(
            "D:P(A;OICI;FA;;;OW)(A;OICI;GRGX;;;{})",
            value.map_err(|_| invalid())?
        )
        .encode_utf16()
        .chain([0])
        .collect();
        let mut descriptor = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            acl.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let attr = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let ok = CreateDirectoryW(name.as_ptr(), &attr);
        let err = io::Error::last_os_error();
        LocalFree(descriptor);
        if ok == 0 {
            return Err(err);
        }
    }
    let image = Image(dir);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(image.0.join("console-transport.exe"))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(image)
}
pub(super) fn spawn() -> io::Result<Worker> {
    let name: Vec<u16> = format!("Streaming.Console.{}", unique()?)
        .encode_utf16()
        .chain([0])
        .collect();
    // SAFETY: all buffers and attributes are valid through CreateProcessW.
    // We retain the suspended process until the OS token has been checked.
    unsafe {
        let mut sid = null_mut();
        if DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) < 0 || sid.is_null() {
            return Err(invalid());
        }
        let sid = Sid(sid);
        let binary = include_bytes!(concat!(env!("OUT_DIR"), "/console-transport"));
        let image = stage(&sid, binary)?;
        let path = image.0.join("console-transport.exe");
        // Hold a read-only, non-replaceable handle across verification and launch.
        let _pin = OpenOptions::new().read(true).share_mode(1).open(&path)?;
        verify_installed(&path, binary)?;
        let exe: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let directory: Vec<u16> = path
            .parent()
            .ok_or_else(invalid)?
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let (stdin, output) = pair(true)?;
        let (stdout, input) = pair(false)?;
        let handles = [stdin.as_raw_handle(), stdout.as_raw_handle()];
        let capabilities = SECURITY_CAPABILITIES {
            AppContainerSid: sid.0,
            ..Default::default()
        };
        let mut size = 0;
        InitializeProcThreadAttributeList(null_mut(), 3, 0, &mut size);
        if size == 0 || size > 65536 {
            return Err(invalid());
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        if InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 3, 0, &mut size) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = List(storage);
        let restricted = 1u32;
        attributes.add(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
        attributes.add(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &capabilities)?;
        attributes.add(PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, &restricted)?;
        let mut startup = STARTUPINFOEXW::default();
        startup.lpAttributeList = attributes.0.as_mut_ptr().cast();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = handles[0];
        startup.StartupInfo.hStdOutput = handles[1];
        let mut pi = PROCESS_INFORMATION::default();
        let env = [0u16, 0];
        if CreateProcessW(
            exe.as_ptr(),
            null_mut(),
            null(),
            null(),
            1,
            CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT
                | CREATE_NO_WINDOW,
            env.as_ptr().cast(),
            directory.as_ptr(),
            &startup.StartupInfo,
            &mut pi,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let process = Process(Arc::new(OwnedHandle::from_raw_handle(pi.hProcess)));
        let thread = OwnedHandle::from_raw_handle(pi.hThread);
        verify_container(pi.hProcess, &sid)?;
        let (stop, wait) = mpsc::channel();
        let limit = process.0.clone();
        std::thread::Builder::new().spawn(move || {
            if wait.recv_timeout(Duration::from_secs(90)) == Err(mpsc::RecvTimeoutError::Timeout) {
                TerminateProcess(limit.as_raw_handle(), 1);
            }
        })?;
        if ResumeThread(thread.as_raw_handle()) == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(Worker {
            pipe: Pipe { input, output },
            _process: process,
            _stop: stop,
            _image: image,
        })
    }
}
