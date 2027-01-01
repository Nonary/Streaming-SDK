//! A machine-wide registry value. Check the key handle before and after
//! reading. Nothing in HKCU, a process environment or a config file is used.
#![allow(unsafe_code)]
use std::ptr::{null, null_mut};
use windows_sys::Win32::{Security::*, System::Registry::*};

struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

fn secure(key: &Key) -> bool {
    let mut data = [0usize; 512];
    let mut bytes = std::mem::size_of_val(&data) as u32;
    let sd = data.as_mut_ptr().cast();
    // SAFETY: OS returns a self-relative descriptor in the aligned buffer.
    unsafe {
        RegGetKeySecurity(
            key.0,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            sd,
            &mut bytes,
        ) == 0
            && trusted(sd)
    }
}

// Only explicit Administrators and SYSTEM full control, Users read.
// Require the owner to be a privileged principal and inheritance disabled.
unsafe fn trusted(sd: PSECURITY_DESCRIPTOR) -> bool {
    let (mut owner, mut dacl) = (null_mut(), null_mut());
    let (mut defaulted, mut present, mut control, mut revision) = (0, 0, 0, 0);
    // SAFETY: callers supply a Windows-generated descriptor that outlives
    // all owner/ACL pointers. Only simple access-allowed ACEs are accepted.
    unsafe {
        if GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted) == 0
            || owner.is_null()
            || (IsWellKnownSid(owner, WinBuiltinAdministratorsSid) == 0
                && IsWellKnownSid(owner, WinLocalSystemSid) == 0)
            || GetSecurityDescriptorControl(sd, &mut control, &mut revision) == 0
            || control & SE_DACL_PROTECTED == 0
            || GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) == 0
            || present == 0
            || dacl.is_null()
            || (*dacl).AceCount != 3
        {
            return false;
        }
        let mut found = 0;
        for i in 0..3 {
            let mut raw = null_mut();
            if GetAce(dacl, i, &mut raw) == 0 || raw.is_null() {
                return false;
            }
            let ace = raw.cast::<ACCESS_ALLOWED_ACE>();
            if (*ace).Header.AceType != 0
                || (*ace).Header.AceFlags != 0
                || (*ace).Header.AceSize < 16
            {
                return false;
            }
            let sid = (&raw mut (*ace).SidStart).cast();
            let mask = (*ace).Mask;
            if IsWellKnownSid(sid, WinLocalSystemSid) != 0 && mask == KEY_ALL_ACCESS {
                found |= 1
            }
            if IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0 && mask == KEY_ALL_ACCESS {
                found |= 2
            }
            if IsWellKnownSid(sid, WinBuiltinUsersSid) != 0 && mask == KEY_READ {
                found |= 4
            }
        }
        found == 7
    }
}

pub(super) fn read() -> Option<Vec<u8>> {
    let mut raw = null_mut();
    // SAFETY: fixed UTF-16 names and a bounded, non-expandable REG_BINARY.
    unsafe {
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            windows_sys::w!("SOFTWARE\\StreamingHostOwnerRecoveryV1"),
            0,
            KEY_READ | KEY_WOW64_64KEY,
            &mut raw,
        ) != 0
        {
            return None;
        }
        let key = Key(raw);
        if !secure(&key) {
            return None;
        }
        let (mut kind, mut size) = (0, 212);
        let mut value = vec![0; 212];
        if RegQueryValueExW(
            key.0,
            windows_sys::w!("Approval"),
            null(),
            &mut kind,
            value.as_mut_ptr(),
            &mut size,
        ) != 0
            || kind != REG_BINARY
            || size != 212
            || !secure(&key)
        {
            return None;
        }
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
    };
    #[test]
    fn exact_machine_acl_only() {
        let valid = "O:BAD:P(A;;KA;;;BA)(A;;KA;;;SY)(A;;KR;;;BU)";
        let check = |s: &str| {
            let s: Vec<_> = s.encode_utf16().chain([0]).collect();
            let mut sd = null_mut();
            unsafe {
                assert_ne!(
                    ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        s.as_ptr(),
                        1,
                        &mut sd,
                        null_mut()
                    ),
                    0
                );
                let ok = trusted(sd);
                LocalFree(sd);
                ok
            }
        };
        assert!(check(valid));
        for altered in [
            valid.replace("KR", "KA"),
            valid.replace("D:P", "D:"),
            valid.replace("O:BA", "O:BU"),
            format!("{valid}(A;;KR;;;WD)"),
        ] {
            assert!(!check(&altered));
        }
    }
}
