//! No host paths, network handles, plugin or desktop APIs in this process.
//! Only stdin/stdout inherited from the creator carry protocol messages.
use std::io;
#[cfg(target_os = "linux")]
pub fn enter() -> io::Result<()> {
    use libc::*;
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000003e;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc00000b7;
    fn ins(code: u32, jt: u8, jf: u8, k: u32) -> sock_filter {
        sock_filter {
            code: code as u16,
            jt,
            jf,
            k,
        }
    }
    let mut rules = vec![
        ins(BPF_LD + BPF_W + BPF_ABS, 0, 0, 4),
        ins(BPF_JMP + BPF_JEQ + BPF_K, 1, 0, ARCH),
        ins(BPF_RET + BPF_K, 0, 0, SECCOMP_RET_KILL_PROCESS),
        ins(BPF_LD + BPF_W + BPF_ABS, 0, 0, 0),
    ];
    let deny = SECCOMP_RET_ERRNO | EPERM as u32;
    for (call, fd) in [(SYS_read, 0), (SYS_write, 1)] {
        rules.extend([
            ins(BPF_JMP + BPF_JEQ + BPF_K, 0, 4, call as u32),
            ins(BPF_LD + BPF_W + BPF_ABS, 0, 0, 16),
            ins(BPF_JMP + BPF_JEQ + BPF_K, 0, 1, fd),
            ins(BPF_RET + BPF_K, 0, 0, SECCOMP_RET_ALLOW),
            ins(BPF_RET + BPF_K, 0, 0, deny),
        ]);
    }
    for call in [
        SYS_exit,
        SYS_exit_group,
        SYS_rt_sigreturn,
        SYS_sigaltstack,
        SYS_rt_sigprocmask,
        SYS_getrandom,
        SYS_clock_gettime,
        SYS_getpid,
        SYS_gettid,
        SYS_futex,
        SYS_brk,
        SYS_mmap,
        SYS_munmap,
        SYS_mremap,
        SYS_madvise,
        SYS_mprotect,
    ] {
        rules.push(ins(BPF_JMP + BPF_JEQ + BPF_K, 0, 1, call as u32));
        rules.push(ins(BPF_RET + BPF_K, 0, 0, SECCOMP_RET_ALLOW));
    }
    rules.push(ins(BPF_RET + BPF_K, 0, 0, deny));
    let filter = sock_fprog {
        len: rules.len() as u16,
        filter: rules.as_mut_ptr(),
    };
    // SAFETY: single threaded startup, filter storage is pinned for prctl.
    unsafe {
        if getuid() == 0
            || getuid() != geteuid()
            || getgid() == 0
            || getgid() != getegid()
            || prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) != 1
            || prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) != 0
            || prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &filter) != 0
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        // Verify the filter on every start, even if the manifest is absent.
        for name in [c"/dev/null", c"/etc/streaming-host/priority-v1.json"] {
            if open(name.as_ptr(), O_RDONLY) != -1
                || io::Error::last_os_error().raw_os_error() != Some(EPERM)
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        if socket(AF_UNIX, SOCK_STREAM, 0) != -1
            || io::Error::last_os_error().raw_os_error() != Some(EPERM)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}
#[cfg(target_os = "macos")]
pub fn enter() -> io::Result<()> {
    use std::ffi::c_char;
    #[link(name = "sandbox")]
    unsafe extern "C" {
        fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> i32;
    }
    // SAFETY: only an embedded profile is accepted, with no path exceptions.
    unsafe {
        let limit = libc::getdtablesize();
        if limit < 3 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        for fd in 3..limit {
            libc::close(fd);
        }
        if libc::issetugid() != 0
            || libc::getuid() == 0
            || libc::getgid() == 0
            || libc::getgid() != libc::getegid()
            || libc::getuid() != libc::geteuid()
            || sandbox_init(
                c"(version 1)(deny default)(allow sysctl-read)(allow process-info* (target self))"
                    .as_ptr(),
                0,
                std::ptr::null_mut(),
            ) != 0
            || std::fs::File::open("/dev/null").is_ok()
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}
#[cfg(windows)]
pub fn enter() -> io::Result<()> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: isize, access: u32, token: *mut isize) -> i32;
        fn GetTokenInformation(
            token: isize,
            class: i32,
            buffer: *mut u32,
            capacity: u32,
            written: *mut u32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CloseHandle(handle: isize) -> i32;
    }
    let mut token = 0;
    // SAFETY: only the primary token of this process is queried.
    unsafe {
        if OpenProcessToken(-1, 8, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut container = 0;
        let mut size = 0;
        let checked = GetTokenInformation(token, 29, &mut container, 4, &mut size);
        CloseHandle(token);
        if checked == 0 || size != 4 || container != 1 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}
