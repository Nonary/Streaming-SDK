//! Darwin process group primitives for the Unix application lifecycle.
use std::{
    mem::size_of_val,
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
};

// Keep stdin open until the owner retires this process. It ignores TERM so
// its group identity stays reserved throughout the application's grace period.
pub(super) fn anchor() -> std::io::Result<Child> {
    let mut c = Command::new("/bin/sh");
    crate::desktop_identity::restrict(&mut c)?;
    c.args(["-c", "trap '' TERM; exec /bin/cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
}

// The anchor stays unreaped during inspection. Only inspect members of its
// own group, never signal individual PIDs returned by an enumeration.
#[allow(unsafe_code)]
pub(super) fn group_has_members(group: u32) -> bool {
    let Some(id) = rustix::process::Pid::from_raw(group as i32) else {
        return true;
    };
    let mut members = [0_i32; 128];
    // SAFETY: the kernel writes at most the supplied buffer size in bytes.
    // proc_listpgrppids returns a count of pid_t elements.
    let count = unsafe {
        libc::proc_listpgrppids(
            group as i32,
            members.as_mut_ptr().cast(),
            size_of_val(&members) as i32,
        )
    };
    if count <= 0 {
        // An empty listing alone cannot distinguish an error from retirement.
        return rustix::process::test_kill_process_group(id) != Err(rustix::io::Errno::SRCH);
    }
    if count as usize >= members.len() {
        return true;
    }
    for pid in &members[..count as usize] {
        if *pid as u32 == group {
            continue;
        }
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdshortinfo>::uninit();
        let bytes = size_of::<libc::proc_bsdshortinfo>() as i32;
        // SAFETY: the destination has the requested size and alignment. Read
        // only a complete structure, treating any unknown status as active.
        let written = unsafe {
            libc::proc_pidinfo(
                *pid,
                libc::PROC_PIDT_SHORTBSDINFO,
                1, // Include exited children that are waiting to be reaped.
                info.as_mut_ptr().cast(),
                bytes,
            )
        };
        if written != bytes {
            return true;
        }
        // SAFETY: proc_pidinfo initialized the full fixed-size BSD record.
        let info = unsafe { info.assume_init() };
        if info.pbsi_pgid == group && info.pbsi_status != libc::SZOMB {
            return true;
        }
    }
    false
}
