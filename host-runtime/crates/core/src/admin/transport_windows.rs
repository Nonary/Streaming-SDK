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
        FreeSid, GetTokenInformation,
        Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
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
    _profile: ContainerProfile,
}
impl Worker {
    pub(super) fn startup_failure(&self, error: io::Error) -> io::Error {
        let mut code = 0;
        // SAFETY: Worker owns the child until after this diagnostic.
        unsafe {
            let process = self._process.0.as_raw_handle();
            if WaitForSingleObject(process, 250) == 0 && GetExitCodeProcess(process, &mut code) != 0
            {
                return io::Error::other(format!(
                    "console worker exited before readiness ({code:#x})"
                ));
            }
        }
        error
    }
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
struct ContainerProfile(Vec<u16>);
impl Drop for ContainerProfile {
    fn drop(&mut self) {
        // Delete only a profile this invocation successfully created, after
        // the pinned worker has exited and the image has been retired.
        unsafe {
            DeleteAppContainerProfile(self.0.as_ptr());
        }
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
// CreateProcess constructs container-specific paths from known directories.
// Pass only those non-secret OS locations. Never inherit the host environment.
fn environment() -> io::Result<Vec<u16>> {
    use windows_sys::Win32::{System::Com::CoTaskMemFree, UI::Shell::*};
    let mut block = Vec::new();
    for (key, id) in [
        ("APPDATA=", FOLDERID_RoamingAppData),
        ("LOCALAPPDATA=", FOLDERID_LocalAppData),
        ("ProgramData=", FOLDERID_ProgramData),
        ("SystemRoot=", FOLDERID_Windows),
        ("TEMP=", FOLDERID_LocalAppData),
        ("TMP=", FOLDERID_LocalAppData),
        ("USERPROFILE=", FOLDERID_Profile),
        ("windir=", FOLDERID_Windows),
    ] {
        block.extend(key.encode_utf16());
        let mut value = null_mut();
        // SAFETY: the known folder API returns a COM-allocated UTF-16 string.
        unsafe {
            if SHGetKnownFolderPath(&id, 0, null_mut(), &mut value) < 0 || value.is_null() {
                return Err(invalid());
            }
            let mut n = 0;
            while *value.add(n) != 0 {
                block.push(*value.add(n));
                n += 1;
            }
            CoTaskMemFree(value.cast());
        }
        if key == "TEMP=" || key == "TMP=" {
            block.extend("\\Temp".encode_utf16());
        }
        block.push(0);
    }
    block.push(0);
    Ok(block)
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
        // A derived SID alone need not have an OS container namespace.
        // Never adopt an existing profile, even after a name collision.
        let hr = CreateAppContainerProfile(
            name.as_ptr(),
            name.as_ptr(),
            name.as_ptr(),
            null(),
            0,
            &mut sid,
        );
        if hr != 0 || sid.is_null() {
            return Err(io::Error::other(format!(
                "create isolated console profile ({hr:#x})"
            )));
        }
        let profile = ContainerProfile(name);
        let sid = Sid(sid);
        let binary = include_bytes!(concat!(env!("OUT_DIR"), "/console-transport"));
        let image = stage(&sid, binary)
            .map_err(|e| io::Error::other(format!("stage restricted console: {e}")))?;
        let path = image.0.join("console-transport.exe");
        // Hold a read-only, non-replaceable handle across verification and launch.
        let _pin = OpenOptions::new().read(true).share_mode(1).open(&path)?;
        verify_installed(&path, binary)?;
        let full: Vec<u16> = path.as_os_str().encode_wide().collect();
        let dos = full.strip_prefix(&[92u16, 92, 63, 92]).unwrap_or(&full);
        let exe: Vec<u16> = dos.iter().copied().chain([0]).collect();
        let mut command: Vec<u16> = [34]
            .into_iter()
            .chain(dos.iter().copied())
            .chain([34, 0])
            .collect();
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
        let env = environment()?;
        if CreateProcessW(
            exe.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT
                | DETACHED_PROCESS,
            env.as_ptr().cast(),
            directory.as_ptr(),
            &startup.StartupInfo,
            &mut pi,
        ) == 0
        {
            return Err(io::Error::other(format!(
                "launch restricted console: {}",
                io::Error::last_os_error()
            )));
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
            _profile: profile,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, *},
        System::Registry::*,
    };
    // Ask the Windows access checker about our actual restricted worker and
    // test account tokens. No registry key is created or modified.
    fn access(process: HANDLE, desired: u32) -> io::Result<bool> {
        let (mut raw, mut copy, mut sd) = (null_mut(), null_mut(), null_mut());
        // SAFETY: owned token handles are released after the access check.
        // The identification copy is never applied to a thread or process.
        unsafe {
            if OpenProcessToken(process, TOKEN_DUPLICATE | TOKEN_QUERY, &mut raw) == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = OwnedHandle::from_raw_handle(raw);
            if DuplicateToken(token.as_raw_handle(), SecurityIdentification, &mut copy) == 0 {
                return Err(io::Error::last_os_error());
            }
            let check = OwnedHandle::from_raw_handle(copy);
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                windows_sys::w!("O:BAG:BAD:P(A;;KA;;;BA)(A;;KA;;;SY)(A;;KR;;;BU)"),
                1,
                &mut sd,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let mapping = GENERIC_MAPPING {
                GenericRead: KEY_READ,
                GenericWrite: KEY_WRITE,
                GenericExecute: KEY_EXECUTE,
                GenericAll: KEY_ALL_ACCESS,
            };
            let mut buffer = [0usize; 128];
            let (mut len, mut granted, mut ok) = (size_of_val(&buffer) as u32, 0, 0);
            let result = AccessCheck(
                sd,
                check.as_raw_handle(),
                desired,
                &mapping,
                buffer.as_mut_ptr().cast(),
                &mut len,
                &mut granted,
                &mut ok,
            );
            let err = io::Error::last_os_error();
            LocalFree(sd);
            if result == 0 {
                return Err(err);
            }
            Ok(ok != 0 && granted & desired == desired)
        }
    }
    #[test]
    fn machine_approval_is_unavailable_to_the_transport() {
        let worker = super::super::ready().expect("confined process");
        let handle = worker._process.0.as_raw_handle();
        assert!(!access(handle, KEY_QUERY_VALUE).unwrap());
        assert!(!access(handle, KEY_SET_VALUE).unwrap());
        assert!(access(unsafe { GetCurrentProcess() }, KEY_QUERY_VALUE).unwrap());
    }
}
