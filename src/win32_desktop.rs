//! Windows desktop session discovery, DPI awareness, host display probing, and user-scoped
//! Named Pipe / Mutex security helpers.

#![cfg(windows)]

use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    path::PathBuf,
    ptr,
    sync::Once,
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HLOCAL, LocalFree,
        },
        Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_USER, TokenUser,
        },
        System::{
            RemoteDesktop::ProcessIdToSessionId,
            StationsAndDesktops::{
                GetProcessWindowStation, GetUserObjectInformationW, UOI_NAME,
            },
            SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW},
            Threading::{CreateMutexW, GetCurrentProcess, OpenMutexW, OpenProcessToken},
        },
        UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        },
    },
    core::{PCWSTR, PWSTR},
};

static DPI_INIT: Once = Once::new();

pub fn enable_per_monitor_dpi_awareness() {
    DPI_INIT.call_once(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    });
}

pub fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub fn is_wayland_host() -> bool {
    false
}

pub fn current_session_id() -> u32 {
    let mut sid = 0u32;
    unsafe {
        let _ = ProcessIdToSessionId(std::process::id(), &mut sid);
    }
    sid
}

pub fn window_station_name() -> Option<String> {
    unsafe {
        let hwinsta = GetProcessWindowStation().ok()?;
        let mut buf = [0u16; 128];
        let mut needed = 0u32;
        GetUserObjectInformationW(
            HANDLE(hwinsta.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * std::mem::size_of::<u16>()) as u32,
            Some(&mut needed),
        )
        .ok()?;
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }
}

pub fn is_interactive_desktop() -> bool {
    window_station_name()
        .map(|s| s.eq_ignore_ascii_case("WinSta0"))
        .unwrap_or(false)
}

pub fn prepare_host() -> Result<()> {
    enable_per_monitor_dpi_awareness();
    if !is_interactive_desktop() {
        let winsta = window_station_name().unwrap_or_else(|| "<unknown>".into());
        eprintln!(
            "Note: running in non-interactive window station '{winsta}' (session {}); \
             if no persistent `iroh-view host` is running inside the logged-in desktop session, \
             desktop capture will be unavailable. Start `iroh-view host` from your Windows desktop session.",
            current_session_id()
        );
    }
    Ok(())
}

pub fn probe() -> Result<()> {
    enable_per_monitor_dpi_awareness();
    let winsta = window_station_name().unwrap_or_else(|| "<unknown>".into());
    println!("os=windows");
    println!("session_id={}", current_session_id());
    println!("window_station={winsta}");
    println!("interactive={}", is_interactive_desktop());
    if let Some(hz) = probe_viewer_refresh_hz() {
        println!("refresh_hz={hz}");
    }
    if let Ok(sid) = current_user_sid() {
        println!("user_sid={sid}");
    }
    Ok(())
}

pub fn probe_viewer_refresh_hz() -> Option<u32> {
    enable_per_monitor_dpi_awareness();
    unsafe {
        let mut dm: DEVMODEW = std::mem::zeroed();
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if EnumDisplaySettingsW(PCWSTR::null(), ENUM_CURRENT_SETTINGS, &mut dm).as_bool() {
            let hz = dm.dmDisplayFrequency;
            if (24..=500).contains(&hz) {
                return Some(hz);
            }
        }
    }
    None
}

pub fn local_hostname() -> Option<String> {
    unsafe {
        let mut len = 0u32;
        let _ = GetComputerNameExW(ComputerNameDnsHostname, None, &mut len);
        if len > 0 {
            let mut buf = vec![0u16; len as usize + 1];
            let mut cap = buf.len() as u32;
            if GetComputerNameExW(
                ComputerNameDnsHostname,
                Some(PWSTR(buf.as_mut_ptr())),
                &mut cap,
            )
            .is_ok()
            {
                let s = String::from_utf16_lossy(&buf[..cap as usize]);
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    std::env::var("COMPUTERNAME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Return the current process token user SID string (e.g. `"S-1-5-21-..."`), used to scope
/// Named Pipes and single-instance mutexes strictly to the current Windows user.
pub fn current_user_sid() -> Result<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .context("OpenProcessToken failed")?;
        struct TokenGuard(HANDLE);
        impl Drop for TokenGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let _guard = TokenGuard(token);

        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        ensure!(needed > 0, "GetTokenInformation(TokenUser) returned 0 size");
        let mut buf = vec![0u8; needed as usize];
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
        .context("GetTokenInformation(TokenUser) failed")?;
        let user = &*(buf.as_ptr().cast::<TOKEN_USER>());
        let mut wide_ptr = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut wide_ptr)
            .context("ConvertSidToStringSidW failed")?;
        struct LocalGuard(HLOCAL);
        impl Drop for LocalGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = LocalFree(Some(self.0));
                }
            }
        }
        let _sid_guard = LocalGuard(HLOCAL(wide_ptr.0.cast()));
        let mut n = 0usize;
        while *wide_ptr.0.add(n) != 0 {
            n += 1;
        }
        Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
            wide_ptr.0, n,
        )))
    }
}

/// RAII owner for a Win32 `PSECURITY_DESCRIPTOR` allocated by
/// `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
pub struct UserSecurityDescriptor {
    sd: PSECURITY_DESCRIPTOR,
}

impl UserSecurityDescriptor {
    /// Build a DACL granting full access strictly to SYSTEM and the current user's SID.
    pub fn current_user_only() -> Result<Self> {
        let sid = current_user_sid()?;
        let sddl = format!("D:(A;;GA;;;SY)(A;;GA;;;{sid})");
        let wide = to_wide_null(&sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .context("ConvertStringSecurityDescriptorToSecurityDescriptorW failed")?;
        }
        Ok(Self { sd })
    }

    pub fn security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for UserSecurityDescriptor {
    fn drop(&mut self) {
        if !self.sd.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.sd.0)));
            }
            self.sd = PSECURITY_DESCRIPTOR::default();
        }
    }
}

pub fn runtime_dir() -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("TEMP")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .context("neither LOCALAPPDATA nor TEMP is set")?;
    let dir = base.join("iroh-view").join("sessions");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn pipe_name(session: &str) -> Result<String> {
    let sid = current_user_sid()?;
    Ok(format!(r"\\.\pipe\iroh-view-{sid}-{session}"))
}

fn mutex_names(session: &str) -> Result<(String, String)> {
    let sid = current_user_sid()?;
    Ok((
        format!(r"Global\iroh-view-{sid}-{session}"),
        format!(r"Local\iroh-view-{sid}-{session}"),
    ))
}

/// RAII single-instance host session mutex. Automatically destroyed by the Windows kernel if the
/// host process crashes or is terminated, eliminating stale session locks.
pub struct SessionLock {
    handle: HANDLE,
}

unsafe impl Send for SessionLock {}
unsafe impl Sync for SessionLock {}

impl SessionLock {
    pub fn acquire(session: &str) -> Result<Self> {
        let (global_name, local_name) = mutex_names(session)?;
        let sd = UserSecurityDescriptor::current_user_only()?;
        let mut sa = sd.security_attributes();
        for name in [&global_name, &local_name] {
            let wide = to_wide_null(name);
            unsafe {
                match CreateMutexW(Some(&mut sa), true, PCWSTR(wide.as_ptr())) {
                    Ok(h) => {
                        if GetLastError() == ERROR_ALREADY_EXISTS {
                            let _ = CloseHandle(h);
                            bail!("session '{session}' already published");
                        }
                        return Ok(Self { handle: h });
                    }
                    Err(_) if name == &global_name => {
                        // Unprivileged tokens without SeCreateGlobalPrivilege fall back to Local\.
                        continue;
                    }
                    Err(e) => return Err(anyhow::anyhow!("CreateMutexW({name}) failed: {e}")),
                }
            }
        }
        bail!("failed to create session mutex for '{session}'")
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && self.handle.0 != ptr::null_mut() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
            self.handle = HANDLE::default();
        }
    }
}

pub fn is_session_lock_held(session: &str) -> bool {
    let Ok((global_name, local_name)) = mutex_names(session) else {
        return false;
    };
    for name in [&global_name, &local_name] {
        let wide = to_wide_null(name);
        unsafe {
            if let Ok(h) = OpenMutexW(
                windows::Win32::System::Threading::SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000),
                false,
                PCWSTR(wide.as_ptr()),
            ) {
                let _ = CloseHandle(h);
                return true;
            }
        }
    }
    // Also probe the cross-session Named Pipe so Session 0 SSH bootstrap can detect a
    // non-elevated Session 1+ host whose mutex fell back to `Local\`.
    is_pipe_available(session)
}

pub fn is_pipe_available(session: &str) -> bool {
    use windows::Win32::{
        Foundation::{ERROR_SEM_TIMEOUT, GetLastError},
        System::Pipes::WaitNamedPipeW,
    };
    let Ok(pipe) = pipe_name(session) else {
        return false;
    };
    let wide = to_wide_null(&pipe);
    unsafe {
        if WaitNamedPipeW(PCWSTR(wide.as_ptr()), 1).as_bool() {
            return true;
        }
        // ERROR_SEM_TIMEOUT means the pipe exists and all instances are momentarily busy.
        GetLastError() == ERROR_SEM_TIMEOUT
    }
}
