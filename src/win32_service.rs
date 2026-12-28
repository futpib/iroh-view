//! Native Windows `LocalSystem` service (`IrohViewService`) for streaming and controlling
//! secure desktops (UAC prompts, Winlogon lock screen, and elevated Administrator windows).
//!
//! Uses the same architecture as Looking Glass (`looking-glass-host.exe`):
//! 1. The service itself runs in Session 0 as `NT AUTHORITY\SYSTEM`.
//! 2. It watches `WTSGetActiveConsoleSessionId()` and `SERVICE_CONTROL_SESSIONCHANGE`.
//! 3. Whenever an interactive console session is active, it duplicates its own `SYSTEM` primary
//!    token, retargets `TokenSessionId` to that console session, and launches `iroh-view.exe host`
//!    inside `WinSta0\Default` with full `SYSTEM` privileges — enabling `OpenInputDesktop` /
//!    `SetThreadDesktop` switching onto `WinSta0\Winlogon` for live DXGI capture and `SendInput`.
//! 4. Inside the interactive session, `win32_desktop::effective_owner_sid()` resolves the logged-in
//!    user's SID via `WTSQueryUserToken`, scoping the Named Pipe DACL strictly to `SYSTEM` + that
//!    logged-in user so SSH bootstraps under that user connect seamlessly without widening access.

#![cfg(windows)]

use crate::{
    protocol::{BootstrapReply, BootstrapRequest, read_message, write_message},
    win32_desktop::{
        UserSecurityDescriptor, effective_owner_sid, session_user_sid, to_wide_null,
    },
};
use anyhow::{Context, Result, bail};
use std::{
    collections::hash_map::RandomState,
    ffi::c_void,
    fs::OpenOptions,
    hash::{BuildHasher, Hasher},
    os::windows::io::AsRawHandle,
    path::PathBuf,
    ptr,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST,
            ERROR_SERVICE_EXISTS, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
        },
        Security::{
            DuplicateTokenEx, SECURITY_ATTRIBUTES, SecurityIdentification, SetTokenInformation,
            TOKEN_ALL_ACCESS, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary,
            TokenSessionId,
        },
        System::{
            RemoteDesktop::WTSGetActiveConsoleSessionId,
            Services::{
                ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW,
                DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
                RegisterServiceCtrlHandlerExW, SC_HANDLE, SC_MANAGER_ALL_ACCESS,
                SC_MANAGER_CONNECT, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN,
                SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
                SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE,
                SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_DEMAND_START,
                SERVICE_ERROR_NORMAL, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
                SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE,
                SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, SERVICE_STOPPED,
                SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
                StartServiceCtrlDispatcherW, StartServiceW,
            },
            Threading::{
                CREATE_NO_WINDOW, CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken,
                PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess,
                WaitForSingleObject,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};

pub const SERVICE_NAME: &str = "IrohViewService";
const SERVICE_DISPLAY_NAME: &str = "iroh-view Interactive Host Service";

const WTS_CONSOLE_CONNECT: u32 = 0x1;
const WTS_CONSOLE_DISCONNECT: u32 = 0x2;
const WTS_SESSION_LOGON: u32 = 0x5;
const WTS_SESSION_LOGOFF: u32 = 0x6;

#[derive(Clone, Debug)]
struct ServiceConfig {
    session: Option<String>,
    no_relay: bool,
    mirror_guard: Option<bool>,
}

#[derive(Clone, Debug)]
struct OneshotLauncherConfig {
    service_name: String,
    pipe: String,
    no_relay: bool,
}

static SERVICE_CFG: OnceLock<ServiceConfig> = OnceLock::new();
static ONESHOT_CFG: OnceLock<OneshotLauncherConfig> = OnceLock::new();
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static SESSION_CHANGED: AtomicBool = AtomicBool::new(false);
static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);
static LOG_LOCK: Mutex<()> = Mutex::new(());

fn log_path() -> PathBuf {
    let dir = PathBuf::from(r"C:\ProgramData\iroh-view");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("service.log")
}

fn host_log_path() -> PathBuf {
    let dir = PathBuf::from(r"C:\ProgramData\iroh-view");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("service-host.log")
}

fn svc_log(msg: &str) {
    let _g = LOG_LOCK.lock();
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path()) {
        use std::io::Write;
        let _ = writeln!(f, "{msg}");
    }
}

struct ScHandleGuard(SC_HANDLE);

impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn build_service_command_line(
    exe: &std::path::Path,
    session: Option<&str>,
    no_relay: bool,
    mirror_guard: Option<bool>,
) -> String {
    let mut cmd = format!("\"{}\" service run", exe.display());
    if let Some(s) = session {
        cmd.push_str(&format!(" --session {s}"));
    }
    if no_relay {
        cmd.push_str(" --no-relay");
    }
    match mirror_guard {
        Some(true) => cmd.push_str(" --mirror-guard"),
        Some(false) => cmd.push_str(" --no-mirror-guard"),
        None => {}
    }
    cmd
}

fn build_host_command_line(exe: &std::path::Path, cfg: &ServiceConfig) -> String {
    let mut cmd = format!("\"{}\" host", exe.display());
    if let Some(s) = &cfg.session {
        cmd.push_str(&format!(" --session {s}"));
    }
    if cfg.no_relay {
        cmd.push_str(" --no-relay");
    }
    match cfg.mirror_guard {
        Some(true) => cmd.push_str(" --mirror-guard"),
        Some(false) => cmd.push_str(" --no-mirror-guard"),
        None => {}
    }
    cmd
}

pub fn install(
    session: Option<String>,
    no_relay: bool,
    mirror_guard: Option<bool>,
) -> Result<()> {
    if let Some(ref s) = session {
        crate::connection::validate_session(s)?;
    }
    let exe = std::env::current_exe().context("failed to determine iroh-view.exe path")?;
    let bin_path = build_service_command_line(&exe, session.as_deref(), no_relay, mirror_guard);
    let svc_name_w = to_wide_null(SERVICE_NAME);
    let disp_name_w = to_wide_null(SERVICE_DISPLAY_NAME);
    let bin_path_w = to_wide_null(&bin_path);

    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
            .context("OpenSCManagerW failed (run `iroh-view service install` as Administrator)")?;
        let _scm_guard = ScHandleGuard(scm);

        let svc = match CreateServiceW(
            scm,
            PCWSTR(svc_name_w.as_ptr()),
            PCWSTR(disp_name_w.as_ptr()),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(bin_path_w.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        ) {
            Ok(h) => {
                println!("Created Windows service '{SERVICE_NAME}' ({bin_path}).");
                h
            }
            Err(e) if e.code() == ERROR_SERVICE_EXISTS.to_hresult() => {
                let h = OpenServiceW(scm, PCWSTR(svc_name_w.as_ptr()), SERVICE_ALL_ACCESS)
                    .context("OpenServiceW failed")?;
                // Stop existing service before updating config so it picks up the new binary/args.
                let mut status = SERVICE_STATUS::default();
                let _ = ControlService(h, SERVICE_CONTROL_STOP, &mut status);
                for _ in 0..30 {
                    if QueryServiceStatus(h, &mut status).is_ok()
                        && status.dwCurrentState == SERVICE_STOPPED
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                ChangeServiceConfigW(
                    h,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(bin_path_w.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR(disp_name_w.as_ptr()),
                )
                .context("ChangeServiceConfigW failed")?;
                println!("Updated existing Windows service '{SERVICE_NAME}' ({bin_path}).");
                h
            }
            Err(e) => return Err(anyhow::anyhow!("CreateServiceW failed: {e}")),
        };
        let _svc_guard = ScHandleGuard(svc);

        match StartServiceW(svc, None) {
            Ok(()) => println!("Started Windows service '{SERVICE_NAME}'."),
            Err(e) if e.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => {
                println!("Windows service '{SERVICE_NAME}' is already running.");
            }
            Err(e) => return Err(anyhow::anyhow!("StartServiceW failed: {e}")),
        }
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let svc_name_w = to_wide_null(SERVICE_NAME);
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
            .context("OpenSCManagerW failed (run `iroh-view service uninstall` as Administrator)")?;
        let _scm_guard = ScHandleGuard(scm);

        let svc = match OpenServiceW(scm, PCWSTR(svc_name_w.as_ptr()), SERVICE_ALL_ACCESS) {
            Ok(h) => h,
            Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                println!("Windows service '{SERVICE_NAME}' is not installed.");
                return Ok(());
            }
            Err(e) => return Err(anyhow::anyhow!("OpenServiceW failed: {e}")),
        };
        let _svc_guard = ScHandleGuard(svc);

        let mut status = SERVICE_STATUS::default();
        let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);
        for _ in 0..30 {
            if QueryServiceStatus(svc, &mut status).is_ok()
                && status.dwCurrentState == SERVICE_STOPPED
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        DeleteService(svc).context("DeleteService failed")?;
    }
    println!("Removed Windows service '{SERVICE_NAME}'.");
    Ok(())
}

pub fn status() -> Result<()> {
    let svc_name_w = to_wide_null(SERVICE_NAME);
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
            .context("OpenSCManagerW failed")?;
        let _scm_guard = ScHandleGuard(scm);
        let svc = match OpenServiceW(scm, PCWSTR(svc_name_w.as_ptr()), SERVICE_QUERY_STATUS) {
            Ok(h) => h,
            Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                println!("service={SERVICE_NAME} state=not_installed");
                return Ok(());
            }
            Err(e) => return Err(anyhow::anyhow!("OpenServiceW failed: {e}")),
        };
        let _svc_guard = ScHandleGuard(svc);
        let mut st = SERVICE_STATUS::default();
        QueryServiceStatus(svc, &mut st).context("QueryServiceStatus failed")?;
        let state_str = match st.dwCurrentState {
            SERVICE_STOPPED => "stopped",
            SERVICE_START_PENDING => "start_pending",
            SERVICE_STOP_PENDING => "stop_pending",
            SERVICE_RUNNING => "running",
            other => {
                println!("service={SERVICE_NAME} state=0x{:x}", other.0);
                return Ok(());
            }
        };
        println!("service={SERVICE_NAME} state={state_str}");
    }
    Ok(())
}

pub fn run_service(
    session: Option<String>,
    no_relay: bool,
    mirror_guard: Option<bool>,
) -> Result<()> {
    let _ = SERVICE_CFG.set(ServiceConfig {
        session,
        no_relay,
        mirror_guard,
    });
    let mut name_w = to_wide_null(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name_w.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR::null(),
            lpServiceProc: None,
        },
    ];
    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr()).context(
            "StartServiceCtrlDispatcherW failed (`iroh-view service run` must be started by Windows SCM; use `iroh-view service install`)",
        )?;
    }
    Ok(())
}

fn report_status(state: SERVICE_STATUS_CURRENT_STATE, wait_hint_ms: u32) {
    let raw = STATUS_HANDLE.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    let controls = if state == SERVICE_RUNNING {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
    } else {
        0
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: controls,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint_ms,
    };
    unsafe {
        let _ = SetServiceStatus(SERVICE_STATUS_HANDLE(raw as *mut c_void), &status);
    }
}

unsafe extern "system" fn service_ctrl_handler(
    control: u32,
    event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP_REQUESTED.store(true, Ordering::Release);
            report_status(SERVICE_STOP_PENDING, 5000);
            0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            if matches!(
                event_type,
                WTS_CONSOLE_CONNECT | WTS_CONSOLE_DISCONNECT | WTS_SESSION_LOGON | WTS_SESSION_LOGOFF
            ) {
                svc_log(&format!("Session change event: 0x{event_type:x}"));
                SESSION_CHANGED.store(true, Ordering::Release);
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => 0,
    }
}

struct SpawnedHost {
    process: HANDLE,
    session_id: u32,
    owner_sid: Option<String>,
}

impl SpawnedHost {
    fn is_alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.process, 0) != WAIT_OBJECT_0 }
    }

    fn terminate(self) {
        unsafe {
            let _ = TerminateProcess(self.process, 0);
            let _ = WaitForSingleObject(self.process, 3000);
            let _ = CloseHandle(self.process);
        }
    }
}

fn spawn_system_command_in_session(
    session_id: u32,
    cmd_str: &str,
    log_path_out: PathBuf,
) -> Result<PROCESS_INFORMATION> {
    let mut cmd_w = to_wide_null(cmd_str);
    let mut desktop_w = to_wide_null(r"winsta0\default");

    unsafe {
        let mut own_token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY | TOKEN_ALL_ACCESS,
            &mut own_token,
        )
        .context("OpenProcessToken(SYSTEM) failed")?;
        let _own_guard = HandleGuard(own_token);

        let mut dup_token = HANDLE::default();
        DuplicateTokenEx(
            own_token,
            TOKEN_ALL_ACCESS,
            None,
            SecurityIdentification,
            TokenPrimary,
            &mut dup_token,
        )
        .context("DuplicateTokenEx failed")?;
        let _dup_guard = HandleGuard(dup_token);

        let sid_val = session_id;
        SetTokenInformation(
            dup_token,
            TokenSessionId,
            (&sid_val as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
        .with_context(|| format!("SetTokenInformation(TokenSessionId={session_id}) failed"))?;

        let log_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(log_path_out)
            .ok();
        let mut sa_inherit = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        let mut si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop_w.as_mut_ptr()),
            ..Default::default()
        };
        let mut inherit_handles = false;
        let _dup_log_guard = if let Some(ref f) = log_file {
            let mut h_log = HANDLE::default();
            if windows::Win32::Foundation::DuplicateHandle(
                GetCurrentProcess(),
                HANDLE(f.as_raw_handle()),
                GetCurrentProcess(),
                &mut h_log,
                0,
                true,
                windows::Win32::Foundation::DUPLICATE_SAME_ACCESS,
            )
            .is_ok()
            {
                si.dwFlags = STARTF_USESTDHANDLES;
                si.hStdOutput = h_log;
                si.hStdError = h_log;
                si.hStdInput = INVALID_HANDLE_VALUE;
                inherit_handles = true;
                Some(HandleGuard(h_log))
            } else {
                None
            }
        } else {
            None
        };
        let _ = &mut sa_inherit;

        let mut pi = PROCESS_INFORMATION::default();
        CreateProcessAsUserW(
            Some(dup_token),
            PCWSTR::null(),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            inherit_handles,
            CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
        .with_context(|| {
            format!("CreateProcessAsUserW failed for session {session_id} ({cmd_str})")
        })?;
        Ok(pi)
    }
}

fn spawn_system_host_in_session(session_id: u32, cfg: &ServiceConfig) -> Result<SpawnedHost> {
    let exe = std::env::current_exe().context("current_exe failed")?;
    let cmd_str = build_host_command_line(&exe, cfg);
    let pi = spawn_system_command_in_session(session_id, &cmd_str, host_log_path())?;
    unsafe {
        let _ = CloseHandle(pi.hThread);
    }
    let owner_sid = session_user_sid(session_id).ok();
    svc_log(&format!(
        "Spawned SYSTEM host pid={} in session {} (owner_sid={:?}): {}",
        pi.dwProcessId, session_id, owner_sid, cmd_str
    ));
    Ok(SpawnedHost {
        process: pi.hProcess,
        session_id,
        owner_sid,
    })
}

fn random_hex_128() -> String {
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u32(std::process::id());
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(h1.finish());
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

/// Launch a one-shot `NT AUTHORITY\SYSTEM` host inside the active interactive console session
/// (`WinSta0\Default`, Session 1+) via an ephemeral `SERVICE_DEMAND_START` Windows service.
///
/// The temporary SCM service is marked for deletion immediately after startup and exits within
/// ~150 ms once it spawns `iroh-view service oneshot-host` into the console session. That child
/// serves only this single SSH-authenticated viewer (with full UAC / Winlogon capture & input)
/// and exits as soon as the viewer disconnects — leaving zero persistent services or daemons.
pub async fn bootstrap_oneshot_via_ephemeral_service(
    request: &BootstrapRequest,
    no_relay: bool,
) -> Result<BootstrapReply> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let active_session = unsafe { WTSGetActiveConsoleSessionId() };
    if active_session == 0xFFFF_FFFF || active_session == 0 {
        bail!("no active interactive console session available");
    }

    let owner_sid = effective_owner_sid()?;
    let nonce = random_hex_128();
    let pipe = format!(r"\\.\pipe\iroh-view-oneshot-{owner_sid}-{nonce}");
    let svc_name = format!("IrohViewOneshot_{}", &nonce[..12]);

    let sd = UserSecurityDescriptor::current_user_only()?;
    let mut sa = sd.security_attributes();
    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(true).reject_remote_clients(true);
    let mut server = unsafe {
        opts.create_with_security_attributes_raw(
            &pipe,
            (&mut sa as *mut windows::Win32::Security::SECURITY_ATTRIBUTES).cast(),
        )
    }
    .with_context(|| format!("failed to create one-shot pipe {pipe}"))?;

    let exe = std::env::current_exe().context("failed to determine iroh-view.exe path")?;
    let mut bin_path = format!(
        "\"{}\" service oneshot-launcher --service-name {} --pipe \"{}\"",
        exe.display(),
        svc_name,
        pipe
    );
    if no_relay {
        bin_path.push_str(" --no-relay");
    }

    let svc_name_w = to_wide_null(&svc_name);
    let bin_path_w = to_wide_null(&bin_path);
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
            .context("OpenSCManagerW failed (Administrator privileges required)")?;
        let _scm_guard = ScHandleGuard(scm);

        let svc = CreateServiceW(
            scm,
            PCWSTR(svc_name_w.as_ptr()),
            PCWSTR(svc_name_w.as_ptr()),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_DEMAND_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(bin_path_w.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
        .context("CreateServiceW(ephemeral oneshot) failed")?;
        let _svc_guard = ScHandleGuard(svc);

        let start_res = StartServiceW(svc, None);
        // Mark the ephemeral service for deletion right away so SCM automatically removes it as
        // soon as the short-lived launcher reports SERVICE_STOPPED (even if SSH disconnects).
        let _ = DeleteService(svc);
        start_res.context("StartServiceW(ephemeral oneshot) failed")?;
    }

    tokio::time::timeout(Duration::from_secs(15), server.connect())
        .await
        .context("timed out waiting for one-shot SYSTEM host to connect")??;
    write_message(&mut server, request).await?;
    let reply: BootstrapReply =
        tokio::time::timeout(Duration::from_secs(15), read_message(&mut server)).await??;
    Ok(reply)
}

pub fn run_oneshot_launcher(service_name: String, pipe: String, no_relay: bool) -> Result<()> {
    let _ = ONESHOT_CFG.set(OneshotLauncherConfig {
        service_name: service_name.clone(),
        pipe,
        no_relay,
    });
    let mut name_w = to_wide_null(&service_name);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name_w.as_mut_ptr()),
            lpServiceProc: Some(oneshot_service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR::null(),
            lpServiceProc: None,
        },
    ];
    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr())
            .context("StartServiceCtrlDispatcherW(oneshot) failed")?;
    }
    Ok(())
}

unsafe extern "system" fn oneshot_ctrl_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    if matches!(control, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN) {
        report_status(SERVICE_STOPPED, 0);
    }
    0
}

unsafe extern "system" fn oneshot_service_main(_argc: u32, _argv: *mut PWSTR) {
    let Some(cfg) = ONESHOT_CFG.get().cloned() else {
        return;
    };
    let svc_name_w = to_wide_null(&cfg.service_name);
    let Ok(handle) = (unsafe {
        RegisterServiceCtrlHandlerExW(
            PCWSTR(svc_name_w.as_ptr()),
            Some(oneshot_ctrl_handler),
            None,
        )
    }) else {
        return;
    };
    STATUS_HANDLE.store(handle.0 as usize, Ordering::Release);
    report_status(SERVICE_START_PENDING, 3000);
    report_status(SERVICE_RUNNING, 0);

    let active_session = unsafe { WTSGetActiveConsoleSessionId() };
    if active_session != 0xFFFF_FFFF && active_session != 0 {
        if let Ok(exe) = std::env::current_exe() {
            let mut cmd = format!(
                "\"{}\" service oneshot-host --pipe \"{}\"",
                exe.display(),
                cfg.pipe
            );
            if cfg.no_relay {
                cmd.push_str(" --no-relay");
            }
            let log_p = PathBuf::from(r"C:\ProgramData\iroh-view").join("oneshot-host.log");
            let _ = std::fs::create_dir_all(r"C:\ProgramData\iroh-view");
            match spawn_system_command_in_session(active_session, &cmd, log_p) {
                Ok(pi) => {
                    svc_log(&format!(
                        "Oneshot launcher spawned SYSTEM host pid={} in session {}",
                        pi.dwProcessId, active_session
                    ));
                    unsafe {
                        let _ = CloseHandle(pi.hThread);
                        let _ = CloseHandle(pi.hProcess);
                    }
                }
                Err(e) => {
                    svc_log(&format!("Oneshot launcher spawn failed: {e:#}"));
                }
            }
        }
    } else {
        svc_log("Oneshot launcher: no active console session.");
    }

    report_status(SERVICE_STOPPED, 0);
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let svc_name_w = to_wide_null(SERVICE_NAME);
    let handle = match unsafe {
        RegisterServiceCtrlHandlerExW(
            PCWSTR(svc_name_w.as_ptr()),
            Some(service_ctrl_handler),
            None,
        )
    } {
        Ok(h) => h,
        Err(e) => {
            svc_log(&format!("RegisterServiceCtrlHandlerExW failed: {e}"));
            return;
        }
    };
    STATUS_HANDLE.store(handle.0 as usize, Ordering::Release);
    report_status(SERVICE_START_PENDING, 3000);
    STOP_REQUESTED.store(false, Ordering::Release);
    SESSION_CHANGED.store(false, Ordering::Release);
    report_status(SERVICE_RUNNING, 0);
    svc_log("IrohViewService running.");

    let cfg = SERVICE_CFG.get().cloned().unwrap_or(ServiceConfig {
        session: None,
        no_relay: false,
        mirror_guard: None,
    });

    let mut child: Option<SpawnedHost> = None;
    let mut backoff_ms = 500u64;

    while !STOP_REQUESTED.load(Ordering::Acquire) {
        let active_session = unsafe { WTSGetActiveConsoleSessionId() };
        let session_event = SESSION_CHANGED.swap(false, Ordering::AcqRel);

        if active_session == 0xFFFF_FFFF || active_session == 0 {
            if let Some(c) = child.take() {
                svc_log("No active console session; stopping child host.");
                c.terminate();
            }
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }

        let current_owner = session_user_sid(active_session).ok();
        let needs_restart = match &child {
            None => true,
            Some(c) if !c.is_alive() => {
                svc_log("Child SYSTEM host exited; restarting.");
                true
            }
            Some(c) if c.session_id != active_session => {
                svc_log(&format!(
                    "Console session changed {} -> {}; restarting host.",
                    c.session_id, active_session
                ));
                true
            }
            Some(c) if c.owner_sid != current_owner => {
                svc_log(&format!(
                    "Console session {} user changed {:?} -> {:?}; restarting host so pipe binds to logged-in user.",
                    active_session, c.owner_sid, current_owner
                ));
                true
            }
            Some(_) if session_event => false,
            Some(_) => false,
        };

        if needs_restart {
            if let Some(c) = child.take() {
                c.terminate();
                std::thread::sleep(Duration::from_millis(250));
            }
            match spawn_system_host_in_session(active_session, &cfg) {
                Ok(spawned) => {
                    child = Some(spawned);
                    backoff_ms = 500;
                }
                Err(e) => {
                    svc_log(&format!("Failed to spawn host in session {active_session}: {e:#}"));
                    std::thread::sleep(Duration::from_millis(backoff_ms));
                    backoff_ms = (backoff_ms * 2).min(5000);
                    continue;
                }
            }
        }

        std::thread::sleep(Duration::from_millis(500));
    }

    if let Some(c) = child.take() {
        svc_log("Service stopping; terminating child host.");
        c.terminate();
    }
    svc_log("IrohViewService stopped.");
    report_status(SERVICE_STOPPED, 0);
}
