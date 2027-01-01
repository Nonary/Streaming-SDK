//! Pin the already logged-in user of this host's interactive desktop.
//! No password, remote session selector or ambient thread impersonation.
use crate::moonlight::extensions::DesktopLaunch;
use std::{
    ffi::OsString,
    io,
    mem::size_of,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr::{null, null_mut},
};
use streaming_host_sdk::{
    application::{LaunchRequest, windows::DesktopProfile},
    logging::Logger,
};
use windows_sys::Win32::{
    Foundation::HANDLE,
    Security::{
        EqualSid, GetTokenInformation, IsWellKnownSid, LookupAccountNameW, SECURITY_MAX_SID_SIZE,
        SidTypeUser, TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        TOKEN_STATISTICS, TOKEN_USER, TokenElevation, TokenIntegrityLevel, TokenSessionId,
        TokenStatistics, TokenUser, WinMediumLabelSid,
    },
    System::{
        Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
        RemoteDesktop::{
            ProcessIdToSessionId, WTS_CURRENT_SESSION, WTS_INFO_CLASS, WTSDomainName,
            WTSFreeMemory, WTSQuerySessionInformationW, WTSUserName,
        },
        Threading::{
            GetProcessId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
    UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId},
};

pub(in crate::moonlight::library::windows) struct Profile {
    shell: OwnedHandle,
    request: Option<LaunchRequest>,
    pub(super) token: OwnedHandle,
    pub(super) environment: Vec<(OsString, OsString)>,
    pub(super) handoff: DesktopLaunch,
    pub(super) inherit_identity: bool,
    pub(super) worker: Option<crate::moonlight::extensions::DesktopWorker>,
    pub(super) logger: Logger,
}

fn unavailable() -> io::Error {
    io::Error::other("The non-elevated user of this Windows desktop could not be verified")
}

impl Profile {
    pub(in crate::moonlight::library::windows) fn allows_default(&self, key: &str) -> bool {
        // A separate desktop worker owns its private environment. The host
        // cannot verify whether it already has a value for this key.
        self.worker.is_none()
            && !self
                .environment
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(key))
    }

    pub(in crate::moonlight::library::windows) fn handles(&self, command: &str) -> bool {
        (self.handoff.handles)(command)
    }

    pub(in crate::moonlight::library::windows) fn current(
        handoff: DesktopLaunch,
        logger: &Logger,
        request: Option<&LaunchRequest>,
        worker: Option<crate::moonlight::extensions::DesktopWorker>,
        profile: DesktopProfile,
    ) -> io::Result<Self> {
        if let DesktopProfile::CurrentProcess { defaults } = profile {
            if worker.is_some() {
                return Err(unavailable());
            }
            return Self::own(handoff, logger, request, defaults);
        }
        let mut pid = 0;
        // SAFETY: GetShellWindow selects only this interactive desktop. Pin the
        // process and recheck its window before accepting a user identity.
        let window = unsafe { GetShellWindow() };
        if window.is_null() || unsafe { GetWindowThreadProcessId(window, &mut pid) } == 0 {
            return Err(unavailable());
        }
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            return Err(unavailable());
        }
        let shell = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut token = null_mut();
        let mut current = 0;
        if unsafe { GetShellWindow() } != window
            || unsafe { GetWindowThreadProcessId(window, &mut current) } == 0
            || current != pid
            || unsafe { OpenProcessToken(raw, TOKEN_QUERY | TOKEN_DUPLICATE, &mut token) } == 0
        {
            return Err(unavailable());
        }
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        verify_user(token.as_raw_handle())?;
        // A provider worker already has its own OS-built profile. Forward
        // only the catalog overrides, never the signed-in user's environment.
        let environment = if worker.is_some() {
            Vec::new()
        } else {
            environment(token.as_raw_handle(), logger)?
        };
        Ok(Self {
            worker,
            shell,
            request: request.cloned(),
            token,
            environment,
            handoff,
            inherit_identity: false,
            logger: logger.clone(),
        })
    }

    /// A provider can request this process's standard identity independently
    /// of who owns the interactive shell. Never substitute a different user.
    fn own(
        handoff: DesktopLaunch,
        logger: &Logger,
        request: Option<&LaunchRequest>,
        defaults: &[&str],
    ) -> io::Result<Self> {
        let mut token = null_mut();
        // SAFETY: opens only this process and its own token.
        let (shell, token) = unsafe {
            let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, std::process::id());
            if raw.is_null() {
                return Err(unavailable());
            }
            let process = OwnedHandle::from_raw_handle(raw);
            if OpenProcessToken(raw, TOKEN_QUERY | TOKEN_DUPLICATE, &mut token) == 0 {
                return Err(unavailable());
            }
            (process, OwnedHandle::from_raw_handle(token))
        };
        if !medium_integrity(token.as_raw_handle())? || elevated(token.as_raw_handle())? {
            return Err(unavailable());
        }
        // Do not forward unrelated environment variables from the host.
        let mut environment = environment(token.as_raw_handle(), logger)?;
        for &name in defaults {
            if !name.is_empty()
                && !name.contains(['=', '\0'])
                && !environment
                    .iter()
                    .any(|(key, _)| key.eq_ignore_ascii_case(std::ffi::OsStr::new(name)))
                && let Some(value) = std::env::var_os(name)
            {
                environment.push((name.into(), value));
            }
        }
        Ok(Self {
            environment,
            worker: None,
            shell,
            request: request.cloned(),
            token,
            handoff,
            inherit_identity: true,
            logger: logger.clone(),
        })
    }

    pub(in crate::moonlight::library::windows) fn begin_cleanup(&mut self) {
        self.request = None;
    }

    pub(super) fn cancelled(&self) -> bool {
        self.request
            .as_ref()
            .is_some_and(LaunchRequest::is_cancelled)
    }

    pub(super) fn verify_worker(&self, process: HANDLE) -> io::Result<()> {
        let mut raw = null_mut();
        // SAFETY: the caller pins the scheduler's worker through the check.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) } == 0 {
            return Err(unavailable());
        }
        let worker = unsafe { OwnedHandle::from_raw_handle(raw) };
        let token = worker.as_raw_handle();
        if self.worker.is_some() {
            // The trusted provider pins and verifies the account itself.
            return if medium_integrity(token)? && !elevated(token)? {
                Ok(())
            } else {
                Err(unavailable())
            };
        }
        verify_user(token)?;
        if !medium_integrity(token)? || logon_id(token)? != logon_id(self.token.as_raw_handle())? {
            return Err(unavailable());
        }
        Ok(())
    }

    pub(super) fn shell_pid(&self) -> u32 {
        unsafe { GetProcessId(self.shell.as_raw_handle()) }
    }
}

fn session_field(field: WTS_INFO_CLASS) -> io::Result<Vec<u16>> {
    let mut buffer = null_mut();
    let mut bytes = 0;
    // SAFETY: WTS owns the returned string until WTSFreeMemory.
    if unsafe {
        WTSQuerySessionInformationW(
            null_mut(),
            WTS_CURRENT_SESSION,
            field,
            &mut buffer,
            &mut bytes,
        )
    } == 0
        || buffer.is_null()
    {
        return Err(unavailable());
    }
    let mut result = unsafe { std::slice::from_raw_parts(buffer, bytes as usize / 2) }.to_vec();
    unsafe { WTSFreeMemory(buffer.cast()) };
    if result.pop() != Some(0) || result.is_empty() || result.contains(&0) {
        return Err(unavailable());
    }
    Ok(result)
}

fn medium_integrity(token: HANDLE) -> io::Result<bool> {
    #[repr(C)]
    struct Label {
        info: TOKEN_MANDATORY_LABEL,
        storage: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut label = Label {
        info: TOKEN_MANDATORY_LABEL::default(),
        storage: [0; SECURITY_MAX_SID_SIZE as usize],
    };
    let mut size = 0;
    // SAFETY: the label includes backing space for the SID through the comparison.
    if unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            (&raw mut label).cast(),
            size_of::<Label>() as u32,
            &mut size,
        )
    } == 0
    {
        return Err(unavailable());
    }
    Ok(unsafe { IsWellKnownSid(label.info.Label.Sid, WinMediumLabelSid) } != 0)
}

fn elevated(token: HANDLE) -> io::Result<bool> {
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = 0;
    // SAFETY: the token remains live and this class uses this fixed layout.
    if unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
    } == 0
    {
        return Err(unavailable());
    }
    Ok(elevation.TokenIsElevated != 0)
}

fn logon_id(token: HANDLE) -> io::Result<(i32, u32)> {
    let mut stats = TOKEN_STATISTICS::default();
    let mut size = 0;
    // SAFETY: the token handle remains live and the information class uses this fixed layout.
    if unsafe {
        GetTokenInformation(
            token,
            TokenStatistics,
            (&raw mut stats).cast(),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut size,
        )
    } == 0
    {
        return Err(unavailable());
    }
    Ok((
        stats.AuthenticationId.HighPart,
        stats.AuthenticationId.LowPart,
    ))
}

/// No handoff provider selected. The current process must already be
/// the standard interactive account of this Windows session.
pub(crate) fn verify_desktop_user() -> io::Result<()> {
    // SAFETY: the current process pseudo-handle remains valid for this call.
    verify_created(
        unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() },
        None,
    )
}

/// For ordinary direct launches pin the actual suspended process token, too.
/// An explicitly selected native identity must match the verified logon.
pub(super) fn verify_created(process: HANDLE, inherited: Option<&Profile>) -> io::Result<()> {
    let mut raw = null_mut();
    // SAFETY: the child or current process handle is pinned by the caller.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) } == 0 {
        return Err(unavailable());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    if let Some(profile) = inherited {
        let actual = token.as_raw_handle();
        if !profile.inherit_identity
            || elevated(actual)?
            || !medium_integrity(actual)?
            || logon_id(actual)? != logon_id(profile.token.as_raw_handle())?
        {
            return Err(unavailable());
        }
        return Ok(());
    }
    verify_user(token.as_raw_handle())
}

fn verify_user(token: HANDLE) -> io::Result<()> {
    let mut session = 0;
    let mut owner = 0u32;
    if elevated(token)? || !medium_integrity(token)? {
        return Err(unavailable());
    }
    let mut bytes = 0;
    #[repr(C)]
    struct User {
        info: TOKEN_USER,
        storage: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut user = User {
        info: TOKEN_USER::default(),
        storage: [0; SECURITY_MAX_SID_SIZE as usize],
    };
    // SAFETY: fixed information classes and aligned output buffers. The
    // variable SID lives in user.storage through the final EqualSid call.
    if unsafe {
        ProcessIdToSessionId(std::process::id(), &mut session) == 0
            || session == 0
            || GetTokenInformation(
                token,
                TokenSessionId,
                (&raw mut owner).cast(),
                size_of::<u32>() as u32,
                &mut bytes,
            ) == 0
            || owner != session
            || GetTokenInformation(
                token,
                TokenUser,
                (&raw mut user).cast(),
                size_of::<User>() as u32,
                &mut bytes,
            ) == 0
    } {
        return Err(unavailable());
    }
    let mut account = session_field(WTSDomainName)?;
    account.push(b'\\' as u16);
    account.extend(session_field(WTSUserName)?);
    account.push(0);
    let mut sid = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
    let mut sid_size = size_of_val(&sid) as u32;
    let mut domain = [0u16; 256];
    let mut length = domain.len() as u32;
    let mut kind = 0;
    // SAFETY: Windows resolves only the qualified local session identity.
    if unsafe {
        LookupAccountNameW(
            null(),
            account.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut sid_size,
            domain.as_mut_ptr(),
            &mut length,
            &mut kind,
        )
    } == 0
        || kind != SidTypeUser
        || unsafe { EqualSid(user.info.User.Sid, sid.as_mut_ptr().cast()) } == 0
    {
        return Err(unavailable());
    }
    Ok(())
}

fn environment(token: HANDLE, logger: &Logger) -> io::Result<Vec<(OsString, OsString)>> {
    let mut raw = null_mut();
    // SAFETY: Windows supplies a double-NUL-terminated UTF-16 environment.
    // Inheritance is off, so elevated host settings never enter this block.
    if unsafe { CreateEnvironmentBlock(&mut raw, token, 0) } == 0 {
        return Err(io::Error::other(
            "Windows could not load the interactive user's environment",
        ));
    }
    let mut variables = Vec::new();
    let mut cursor = raw.cast::<u16>();
    while unsafe { *cursor } != 0 {
        let mut len = 0;
        while unsafe { *cursor.add(len) } != 0 {
            len += 1;
        }
        let entry = unsafe { std::slice::from_raw_parts(cursor, len) };
        if let Some(index) = entry[1..].iter().position(|&c| c == b'=' as u16) {
            variables.push((
                OsString::from_wide(&entry[..=index]),
                OsString::from_wide(&entry[index + 2..]),
            ));
        }
        cursor = unsafe { cursor.add(len + 1) };
    }
    if unsafe { DestroyEnvironmentBlock(raw) } == 0 {
        let _ = logger.log_warning(
            "User environment cleanup failed",
            "Windows did not release the temporary environment block",
            "The launch continues with the copied desktop environment",
        );
    }
    if !variables
        .iter()
        .any(|(key, value)| key.eq_ignore_ascii_case("USERPROFILE") && !value.is_empty())
    {
        return Err(io::Error::other(
            "The interactive user's Windows profile is not loaded",
        ));
    }
    Ok(variables)
}
