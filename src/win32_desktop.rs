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
            Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW},
            RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken},
            StationsAndDesktops::{
                CloseDesktop, DESKTOP_ACCESS_FLAGS, GetProcessWindowStation, GetThreadDesktop,
                GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
            },
            SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW},
            Threading::{
                CreateMutexW, GetCurrentProcess, GetCurrentThreadId, OpenMutexW, OpenProcessToken,
            },
        },
        UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        },
    },
    core::{PCWSTR, PWSTR},
};

pub const SYSTEM_SID: &str = "S-1-5-18";

/// Access mask needed to inspect and attach a thread to an input desktop (`Default` or `Winlogon`).
const DESKTOP_SWITCH_AND_IO: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0x01FF);
const DESKTOP_READ_OBJECTS: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0x0001);

/// Result of synchronizing the current thread's Win32 desktop with the active input desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputDesktopState {
    /// Calling thread is attached to the active input desktop (`"Default"`, `"Winlogon"`, etc.).
    Attached { name: String, switched: bool },
    /// Active input desktop is a secure desktop (UAC / Winlogon) and this process lacks
    /// `NT AUTHORITY\SYSTEM` privileges to open or attach to it.
    SecureDesktopDenied,
}

pub fn desktop_name(hdesk: HDESK) -> Option<String> {
    if hdesk.is_invalid() || hdesk.0.is_null() {
        return None;
    }
    unsafe {
        let mut buf = [0u16; 128];
        let mut needed = 0u32;
        GetUserObjectInformationW(
            HANDLE(hdesk.0),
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

pub fn current_thread_desktop_name() -> Option<String> {
    unsafe { GetThreadDesktop(GetCurrentThreadId()).ok().and_then(desktop_name) }
}

/// Returns `true` when the active input desktop is not `"Default"` (i.e. UAC secure desktop
/// or Winlogon lock screen).
pub fn is_input_desktop_secure() -> bool {
    unsafe {
        match OpenInputDesktop(Default::default(), false, DESKTOP_READ_OBJECTS) {
            Ok(hdesk) => {
                let name = desktop_name(hdesk);
                let _ = CloseDesktop(hdesk);
                name.is_some_and(|n| !n.eq_ignore_ascii_case("Default"))
            }
            Err(_) => is_interactive_desktop(),
        }
    }
}

/// Keeps a capture or input thread attached to whichever Win32 desktop currently owns user input
/// (`WinSta0\Default` normally, `WinSta0\Winlogon` during UAC prompts and the lock screen when
/// running as `NT AUTHORITY\SYSTEM`).
pub struct ThreadDesktopTracker {
    current_name: Option<String>,
    owned_hdesk: Option<HDESK>,
}

// SAFETY: Each tracker is owned exclusively by a single worker thread (capture or input).
unsafe impl Send for ThreadDesktopTracker {}

impl ThreadDesktopTracker {
    pub fn new() -> Self {
        Self {
            current_name: current_thread_desktop_name(),
            owned_hdesk: None,
        }
    }

    /// Lightweight check used from idle-skip paths to detect when the active input desktop has
    /// changed away from the desktop this thread is currently attached to.
    pub fn input_desktop_differs(&self) -> bool {
        unsafe {
            match OpenInputDesktop(Default::default(), false, DESKTOP_READ_OBJECTS) {
                Ok(hdesk) => {
                    let name = desktop_name(hdesk);
                    let _ = CloseDesktop(hdesk);
                    match (&self.current_name, name) {
                        (Some(cur), Some(active)) => !cur.eq_ignore_ascii_case(&active),
                        (None, Some(_)) => true,
                        _ => false,
                    }
                }
                Err(_) => is_interactive_desktop(),
            }
        }
    }

    /// Synchronize the calling thread's desktop with the active input desktop.
    ///
    /// Note: Win32 `SetThreadDesktop` fails if the calling thread currently owns any `HWND` or
    /// Win32 hooks; call this only from windowless capture/input worker threads.
    pub fn sync(&mut self) -> InputDesktopState {
        unsafe {
            let input_hdesk = match OpenInputDesktop(Default::default(), false, DESKTOP_SWITCH_AND_IO)
            {
                Ok(h) => h,
                Err(_) => {
                    if is_interactive_desktop() {
                        return InputDesktopState::SecureDesktopDenied;
                    }
                    return InputDesktopState::Attached {
                        name: self
                            .current_name
                            .clone()
                            .unwrap_or_else(|| "Default".into()),
                        switched: false,
                    };
                }
            };

            let target_name = desktop_name(input_hdesk).unwrap_or_else(|| "Default".into());
            let cur_name = current_thread_desktop_name();
            if cur_name
                .as_deref()
                .is_some_and(|cur| cur.eq_ignore_ascii_case(&target_name))
            {
                let _ = CloseDesktop(input_hdesk);
                self.current_name = Some(target_name.clone());
                return InputDesktopState::Attached {
                    name: target_name,
                    switched: false,
                };
            }

            if SetThreadDesktop(input_hdesk).is_ok() {
                if let Some(prev) = self.owned_hdesk.replace(input_hdesk) {
                    let _ = CloseDesktop(prev);
                }
                self.current_name = Some(target_name.clone());
                InputDesktopState::Attached {
                    name: target_name,
                    switched: true,
                }
            } else {
                let _ = CloseDesktop(input_hdesk);
                if !target_name.eq_ignore_ascii_case("Default") {
                    InputDesktopState::SecureDesktopDenied
                } else {
                    InputDesktopState::Attached {
                        name: cur_name.unwrap_or_else(|| "Default".into()),
                        switched: false,
                    }
                }
            }
        }
    }
}

impl Default for ThreadDesktopTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ThreadDesktopTracker {
    fn drop(&mut self) {
        if let Some(h) = self.owned_hdesk.take() {
            unsafe {
                let _ = CloseDesktop(h);
            }
        }
    }
}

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
        println!("running_as_system={}", sid == SYSTEM_SID);
    }
    if let Ok(owner) = effective_owner_sid() {
        println!("owner_sid={owner}");
    }
    println!("secure_desktop={}", is_input_desktop_secure());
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

fn sid_from_token(token: HANDLE) -> Result<String> {
    unsafe {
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

/// Return the current process token user SID string (e.g. `"S-1-5-21-..."`).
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
        sid_from_token(token)
    }
}

pub fn is_running_as_system() -> bool {
    current_user_sid().is_ok_and(|sid| sid == SYSTEM_SID)
}

/// Query the logged-in interactive user's SID for a Windows session (requires `SYSTEM` /
/// `SeTcbPrivilege`).
pub fn session_user_sid(session_id: u32) -> Result<String> {
    unsafe {
        let mut token = HANDLE::default();
        WTSQueryUserToken(session_id, &mut token)
            .with_context(|| format!("WTSQueryUserToken({session_id}) failed"))?;
        struct TokenGuard(HANDLE);
        impl Drop for TokenGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let _guard = TokenGuard(token);
        sid_from_token(token)
    }
}

/// Return the SID that owns this `iroh-view` session's Named Pipe, mutex, and runtime metadata.
///
/// Normally this is the current user's SID. When `iroh-view host` runs as `NT AUTHORITY\SYSTEM`
/// inside an interactive desktop session (via `iroh-view service`) so it can stream and control
/// UAC/Winlogon secure desktops, this resolves the logged-in session user's SID so SSH bootstraps
/// under that user account seamlessly discover and connect to the host.
pub fn effective_owner_sid() -> Result<String> {
    let cur = current_user_sid()?;
    if cur == SYSTEM_SID {
        let sid = current_session_id();
        if sid > 0
            && let Ok(user_sid) = session_user_sid(sid)
        {
            return Ok(user_sid);
        }
    }
    Ok(cur)
}

fn user_profile_dir_for_sid(sid: &str) -> Option<PathBuf> {
    let subkey = to_wide_null(&format!(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\{sid}"
    ));
    let value_name = to_wide_null("ProfileImagePath");
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let mut size = 0u32;
    unsafe {
        if RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            flags,
            None,
            None,
            Some(&mut size),
        )
        .is_err()
            || size < 2
        {
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        if RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            flags,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .is_err()
        {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let path = String::from_utf16_lossy(&buf[..len]);
        let trimmed = path.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    }
}

/// RAII owner for a Win32 `PSECURITY_DESCRIPTOR` allocated by
/// `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
pub struct UserSecurityDescriptor {
    sd: PSECURITY_DESCRIPTOR,
}

impl UserSecurityDescriptor {
    /// Build a DACL granting full access strictly to SYSTEM and the session owner's SID.
    pub fn current_user_only() -> Result<Self> {
        let sid = effective_owner_sid()?;
        let sddl = if sid == SYSTEM_SID {
            "D:(A;;GA;;;SY)".to_owned()
        } else {
            format!("D:(A;;GA;;;SY)(A;;GA;;;{sid})")
        };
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
    if is_running_as_system()
        && let Ok(owner_sid) = effective_owner_sid()
        && owner_sid != SYSTEM_SID
        && let Some(profile) = user_profile_dir_for_sid(&owner_sid)
    {
        let dir = profile
            .join("AppData")
            .join("Local")
            .join("iroh-view")
            .join("sessions");
        std::fs::create_dir_all(&dir)?;
        return Ok(dir);
    }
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
    let sid = effective_owner_sid()?;
    Ok(format!(r"\\.\pipe\iroh-view-{sid}-{session}"))
}

fn mutex_names(session: &str) -> Result<(String, String)> {
    let sid = effective_owner_sid()?;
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
