//! Windows host backend:
//! - `Win32Display`: monitor/layout/window enumeration, selection resolution, lock-screen detection,
//!   display wake, window restore, and interactive window picker.
//! - `Win32Capture`: DXGI Desktop Duplication (`IDXGIOutputDuplication`) with hardware dirty-rect
//!   idle skip and hardware cursor metadata, plus GDI `BitBlt` / `PrintWindow(PW_RENDERFULLCONTENT)`
//!   for single-window capture and universal fallback.
//! - `Win32InputSink`: `SendInput` (mouse, wheel, hardware-scancode & Unicode keyboard) and
//!   `InitializeTouchInjection` / `InjectTouchInput` multitouch injection.
//! - `fixture`: animated Win32 test windows with JSON input-event report for E2E verification.

#![cfg(windows)]

use crate::{
    capture_types::{CaptureMode, CapturedFrame, DamagePoll},
    cursor::{CursorPoll, CursorShapeData, CursorTracker},
    protocol::{
        Input, Selection, Source, StreamStatus, TouchPhase, match_app_indices,
        pick_lock_screen_source, place_window_inside_bounds,
    },
    win32_desktop::{
        InputDesktopState, ThreadDesktopTracker, enable_per_monitor_dpi_awareness,
        is_input_desktop_secure, to_wide_null,
    },
    win32_keymap::{Win32KeyAction, keysym_to_win32},
};
use anyhow::{Context, Result, bail, ensure};
use ffmpeg_next as ff;
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    ptr,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
                D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                ID3D11Texture2D,
            },
            Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
            Dxgi::{
                Common::DXGI_FORMAT_B8G8R8A8_UNORM, CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST,
                DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIFactory1, IDXGIOutput1,
                IDXGIOutputDuplication, IDXGIResource,
            },
            Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap,
                CreateCompatibleDC, CreateSolidBrush, DEVMODEW, DIB_RGB_COLORS, DeleteDC,
                DeleteObject, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW,
                FillRect, GetDC, GetDIBits, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR,
                MONITORINFOEXW, ReleaseDC, SRCCOPY, SelectObject,
            },
        },
        Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
        System::{
            LibraryLoader::GetModuleHandleW,
            Power::{ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState},
            Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
        UI::{
            Input::{
                KeyboardAndMouse::{
                    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
                    KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
                    KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE,
                    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
                    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
                    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
                    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
                    VIRTUAL_KEY, VK_ESCAPE, VK_LBUTTON,
                },
                Pointer::{
                    InitializeTouchInjection, InjectTouchInput, POINTER_FLAG_CANCELED,
                    POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE,
                    POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_TOUCH_INFO,
                    TOUCH_FEEDBACK_DEFAULT,
                },
            },
            WindowsAndMessaging::{
                CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
                EnumWindows, GA_ROOT, GW_OWNER, GetAncestor, GetClientRect, GetCursorPos,
                GetSystemMetrics, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
                GetWindowTextW, GetWindowThreadProcessId, HICON, IDC_ARROW, IsIconic, IsWindow,
                IsWindowVisible, LoadCursorW, MONITORINFOF_PRIMARY, MSG, PM_REMOVE, PeekMessageW,
                PostQuitMessage, RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
                SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_MAXIMIZE, SW_RESTORE, SWP_NOACTIVATE,
                SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos, ShowWindow,
                TranslateMessage, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN,
                WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN, WNDCLASSW, WS_EX_TOOLWINDOW,
                WS_OVERLAPPEDWINDOW, WS_VISIBLE, WindowFromPoint,
            },
        },
    },
    core::{BOOL, Interface, PCWSTR, PWSTR},
};

const TOUCH_MASK_CONTACTAREA: u32 = 0x0000_0001;
const TOUCH_MASK_ORIENTATION: u32 = 0x0000_0002;
const TOUCH_MASK_PRESSURE: u32 = 0x0000_0004;

const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
const XBUTTON1_DATA: u32 = 0x0001;
const XBUTTON2_DATA: u32 = 0x0002;
const WHEEL_DELTA: i32 = 120;
/// Reserved non-zero synthetic Source IDs for Windows layout and monitors.
/// Source ID `0` is reserved by the wire protocol for audio (`viewer.rs` routes `source == 0`
/// datagrams to the Opus decoder), so video sources MUST NEVER use ID `0`.
const WIN32_LAYOUT_ID: u64 = (1u64 << 63) | 1;
const WIN32_MONITOR_ID_BASE: u64 = (1u64 << 63) | 0x100;
const PT_TOUCH: u32 = 2;

// ============================================================================
// Display & Window Discovery (`Win32Display`)
// ============================================================================

pub struct Win32Display;

impl Win32Display {
    pub fn open() -> Result<Self> {
        enable_per_monitor_dpi_awareness();
        Ok(Self)
    }

    pub fn name(&self) -> String {
        format!("win32-session-{}", crate::win32_desktop::current_session_id())
    }

    pub fn root(&self) -> u64 {
        0
    }

    pub fn monitors(&self) -> Result<Vec<Source>> {
        let mut out: Vec<Source> = Vec::new();
        unsafe extern "system" fn enum_mon(
            hmon: HMONITOR,
            _hdc: HDC,
            _rect: *mut RECT,
            data: LPARAM,
        ) -> BOOL {
            let out = unsafe { &mut *(data.0 as *mut Vec<Source>) };
            let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo) }.as_bool() {
                let r = info.monitorInfo.rcMonitor;
                let w = (r.right - r.left).max(0) as u32;
                let h = (r.bottom - r.top).max(0) as u32;
                if w > 0 && h > 0 {
                    let dev_len = info
                        .szDevice
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(info.szDevice.len());
                    let raw_dev = String::from_utf16_lossy(&info.szDevice[..dev_len]);
                    let short_name = raw_dev
                        .strip_prefix(r"\\.\")
                        .unwrap_or(&raw_dev)
                        .to_owned();
                    let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
                    dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
                    let refresh_hz = unsafe {
                        if EnumDisplaySettingsW(
                            PCWSTR(info.szDevice.as_ptr()),
                            ENUM_CURRENT_SETTINGS,
                            &mut dm,
                        )
                        .as_bool()
                            && (24..=500).contains(&dm.dmDisplayFrequency)
                        {
                            Some(dm.dmDisplayFrequency)
                        } else {
                            None
                        }
                    };
                    let primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
                    out.push(Source {
                        id: WIN32_MONITOR_ID_BASE + (out.len() as u64),
                        kind: "screen".into(),
                        title: short_name,
                        app: String::new(),
                        x: r.left,
                        y: r.top,
                        width: w,
                        height: h,
                        primary,
                        refresh_hz,
                        parent: None,
                    });
                }
            }
            BOOL(1)
        }
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(enum_mon),
                LPARAM((&mut out as *mut Vec<Source>) as isize),
            );
        }
        if out.is_empty() {
            let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
            let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
            let w = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(1280) as u32;
            let h = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(720) as u32;
            out.push(Source {
                id: WIN32_MONITOR_ID_BASE,
                kind: "screen".into(),
                title: "DISPLAY1".into(),
                app: String::new(),
                x,
                y,
                width: w,
                height: h,
                primary: true,
                refresh_hz: Some(60),
                parent: None,
            });
        }
        Ok(out)
    }

    pub fn windows_list(&self) -> Result<Vec<Source>> {
        let mut out: Vec<Source> = Vec::new();
        unsafe extern "system" fn enum_win(hwnd: HWND, data: LPARAM) -> BOOL {
            let out = unsafe { &mut *(data.0 as *mut Vec<Source>) };
            if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
                return BOOL(1);
            }
            let ex_style = unsafe { GetWindowLongW(hwnd, windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE) } as u32;
            if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
                return BOOL(1);
            }
            // Skip DWM-cloaked UWP/virtual-desktop hidden windows.
            let mut cloaked: u32 = 0;
            let _ = unsafe {
                DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_CLOAKED,
                    (&mut cloaked as *mut u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                )
            };
            if cloaked != 0 {
                return BOOL(1);
            }

            let title = window_title(hwnd);
            if title.is_empty() {
                return BOOL(1);
            }
            let rect = window_bounds(hwnd);
            let w = (rect.right - rect.left).max(0) as u32;
            let h = (rect.bottom - rect.top).max(0) as u32;
            if !unsafe { IsIconic(hwnd) }.as_bool() && (w < 16 || h < 16) {
                return BOOL(1);
            }

            let app = window_process_name(hwnd);
            let owner = unsafe { GetWindow(hwnd, GW_OWNER) }
                .ok()
                .filter(|h| !h.0.is_null())
                .map(|h| h.0 as usize as u64);

            out.push(Source {
                id: hwnd.0 as usize as u64,
                kind: "window".into(),
                title,
                app,
                x: rect.left,
                y: rect.top,
                width: w.max(16),
                height: h.max(16),
                primary: false,
                refresh_hz: None,
                parent: owner,
            });
            BOOL(1)
        }
        unsafe {
            let _ = EnumWindows(
                Some(enum_win),
                LPARAM((&mut out as *mut Vec<Source>) as isize),
            );
        }
        Ok(out)
    }

    pub fn sources(&self) -> Result<Vec<Source>> {
        let mut all = Vec::new();
        let monitors = self.monitors()?;
        let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(1) as u32;
        let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(1) as u32;
        let max_hz = monitors.iter().filter_map(|m| m.refresh_hz).max();
        all.push(Source {
            id: WIN32_LAYOUT_ID,
            kind: "layout".into(),
            title: "Desktop Layout".into(),
            app: String::new(),
            x: vx,
            y: vy,
            width: vw,
            height: vh,
            primary: false,
            refresh_hz: max_hz,
            parent: None,
        });
        all.extend(monitors);
        all.extend(self.windows_list()?);
        Ok(all)
    }

    pub fn is_screen_locked(&self) -> bool {
        is_input_desktop_secure()
    }

    pub fn resolve_selection(
        &self,
        selection: &Selection,
    ) -> Result<(Vec<Source>, Vec<Source>, StreamStatus)> {
        let all = self.sources()?;
        let locked = self.is_screen_locked();

        match selection {
            Selection::Layout => {
                let chosen = all
                    .iter()
                    .find(|s| s.kind == "layout")
                    .cloned()
                    .into_iter()
                    .collect();
                let status = if locked {
                    StreamStatus::ScreenLocked {
                        locker: "Winlogon".into(),
                    }
                } else {
                    StreamStatus::Active
                };
                Ok((all, chosen, status))
            }
            Selection::Screen(target) => {
                let screens: Vec<Source> =
                    all.iter().filter(|s| s.kind == "screen").cloned().collect();
                let picked = if target.is_empty() || target.eq_ignore_ascii_case("primary") {
                    screens
                        .iter()
                        .find(|s| s.primary)
                        .or_else(|| screens.first())
                        .cloned()
                } else if let Ok(idx) = target.parse::<usize>() {
                    screens.get(idx).cloned().or_else(|| screens.first().cloned())
                } else {
                    let lower = target.to_ascii_lowercase();
                    screens
                        .iter()
                        .find(|s| s.title.to_ascii_lowercase() == lower)
                        .or_else(|| {
                            screens
                                .iter()
                                .find(|s| s.title.to_ascii_lowercase().contains(&lower))
                        })
                        .cloned()
                };
                let chosen = picked.into_iter().collect();
                let status = if locked {
                    StreamStatus::ScreenLocked {
                        locker: "Winlogon".into(),
                    }
                } else {
                    StreamStatus::Active
                };
                Ok((all, chosen, status))
            }
            Selection::Window(id) => {
                let hwnd = HWND(*id as usize as *mut _);
                if locked {
                    let lock_src = pick_lock_screen_source(&all, &[]).into_iter().collect();
                    return Ok((
                        all,
                        lock_src,
                        StreamStatus::ScreenLocked {
                            locker: "Winlogon".into(),
                        },
                    ));
                }
                if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                    return Ok((all, Vec::new(), StreamStatus::WindowClosed { id: *id }));
                }
                if unsafe { IsIconic(hwnd) }.as_bool() {
                    return Ok((
                        all,
                        Vec::new(),
                        StreamStatus::WindowMinimized {
                            id: *id,
                            title: window_title(hwnd),
                        },
                    ));
                }
                let found = all.iter().find(|s| s.kind == "window" && s.id == *id).cloned();
                match found {
                    Some(src) => Ok((all, vec![src], StreamStatus::Active)),
                    None => {
                        let rect = window_bounds(hwnd);
                        let w = (rect.right - rect.left).max(16) as u32;
                        let h = (rect.bottom - rect.top).max(16) as u32;
                        Ok((
                            all,
                            vec![Source {
                                id: *id,
                                kind: "window".into(),
                                title: window_title(hwnd),
                                app: window_process_name(hwnd),
                                x: rect.left,
                                y: rect.top,
                                width: w,
                                height: h,
                                primary: false,
                                refresh_hz: None,
                                parent: None,
                            }],
                            StreamStatus::Active,
                        ))
                    }
                }
            }
            Selection::App(app_query) => {
                if locked {
                    let lock_src = pick_lock_screen_source(&all, &[]).into_iter().collect();
                    return Ok((
                        all,
                        lock_src,
                        StreamStatus::ScreenLocked {
                            locker: "Winlogon".into(),
                        },
                    ));
                }
                let windows: Vec<Source> =
                    all.iter().filter(|s| s.kind == "window").cloned().collect();
                let pairs: Vec<(&str, &str)> = windows
                    .iter()
                    .map(|w| (w.app.as_str(), w.title.as_str()))
                    .collect();
                let indices = match_app_indices(&pairs, app_query);
                let mut active = Vec::new();
                let mut minimized_count = 0usize;
                for i in indices {
                    let s = &windows[i];
                    let hwnd = HWND(s.id as usize as *mut _);
                    if unsafe { IsIconic(hwnd) }.as_bool() {
                        minimized_count += 1;
                    } else {
                        active.push(s.clone());
                    }
                }
                if !active.is_empty() {
                    Ok((all, active, StreamStatus::Active))
                } else if minimized_count > 0 {
                    Ok((
                        all,
                        Vec::new(),
                        StreamStatus::AppMinimized {
                            app: app_query.clone(),
                        },
                    ))
                } else {
                    Ok((
                        all,
                        Vec::new(),
                        StreamStatus::WaitingForApp {
                            app: app_query.clone(),
                        },
                    ))
                }
            }
        }
    }

    pub fn wake_display(&self) -> Result<()> {
        unsafe {
            let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
            // Tiny relative 0-delta mouse nudge wakes the Windows monitor cleanly without moving cursor.
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
        Ok(())
    }

    pub fn restore_window(&self, id: u64, maximize: bool) -> Result<()> {
        let hwnd = HWND(id as usize as *mut _);
        ensure!(
            unsafe { IsWindow(Some(hwnd)) }.as_bool(),
            "window 0x{id:x} no longer exists"
        );
        unsafe {
            let _ = ShowWindow(hwnd, if maximize { SW_MAXIMIZE } else { SW_RESTORE });
            // Pull off-screen windows back inside the virtual desktop bounds cleanly.
            let rect = window_bounds(hwnd);
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32;
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32;
            let w = (rect.right - rect.left).max(1) as u32;
            let h = (rect.bottom - rect.top).max(1) as u32;
            let (nx, ny, _, _) = place_window_inside_bounds(w, h, (vx, vy, vw, vh));
            if nx != rect.left || ny != rect.top {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    nx,
                    ny,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(())
    }

    pub fn restore_app(&self, app: &str, maximize: bool) -> Result<usize> {
        let windows = self.windows_list()?;
        let pairs: Vec<(&str, &str)> = windows
            .iter()
            .map(|w| (w.app.as_str(), w.title.as_str()))
            .collect();
        let indices = match_app_indices(&pairs, app);
        let mut count = 0;
        for i in indices {
            if self.restore_window(windows[i].id, maximize).is_ok() {
                count += 1;
            }
        }
        Ok(count)
    }
}

/// Interactively pick a top-level Windows window by clicking it (Esc cancels).
pub fn pick_window() -> Result<u64> {
    enable_per_monitor_dpi_awareness();
    eprintln!("Click the window you want to stream (press Esc to cancel)...");
    // Wait for any currently-held mouse button to release first.
    while unsafe { (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0 } {
        std::thread::sleep(Duration::from_millis(15));
    }
    loop {
        if unsafe { (GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 & 0x8000) != 0 } {
            bail!("window pick cancelled");
        }
        if unsafe { (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0 } {
            let mut pt = POINT::default();
            unsafe {
                if GetCursorPos(&mut pt).is_ok() {
                    let hit = WindowFromPoint(pt);
                    if !hit.0.is_null() {
                        let root = GetAncestor(hit, GA_ROOT);
                        let chosen = if !root.0.is_null() { root } else { hit };
                        return Ok(chosen.0 as usize as u64);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let got = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..got.max(0) as usize])
    }
}

fn window_bounds(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    unsafe {
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
        .is_err()
        {
            let _ = GetWindowRect(hwnd, &mut rect);
        }
    }
    rect
}

fn window_process_name(hwnd: HWND) -> String {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return String::new();
        }
        let Ok(proc_h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            proc_h,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(proc_h);
        if !ok || len == 0 {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        std::path::Path::new(&full)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_owned()
    }
}

// ============================================================================
// Screen / Layout / Window Capture (`Win32Capture`)
// ============================================================================

struct DxgiOutputDupl {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    staging_dims: (u32, u32),
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
    has_frame: bool,
    last_frame: Option<ff::frame::Video>,
}

// SAFETY: DxgiOutputDupl lives exclusively on the Track capture thread.
unsafe impl Send for DxgiOutputDupl {}

impl DxgiOutputDupl {
    fn open_for_rect(target_x: i32, target_y: i32, target_w: u32, target_h: u32) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().context("CreateDXGIFactory1 failed")?;
            let mut adapter_idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                adapter_idx += 1;
                let mut out_idx = 0u32;
                while let Ok(output) = adapter.EnumOutputs(out_idx) {
                    out_idx += 1;
                    let Ok(desc) = output.GetDesc() else {
                        continue;
                    };
                    let r = desc.DesktopCoordinates;
                    let ow = (r.right - r.left).max(0) as u32;
                    let oh = (r.bottom - r.top).max(0) as u32;
                    if r.left == target_x && r.top == target_y && ow == target_w && oh == target_h {
                        let output1: IDXGIOutput1 = output
                            .cast()
                            .context("IDXGIOutput1 cast failed")?;
                        let mut device: Option<ID3D11Device> = None;
                        let mut context: Option<ID3D11DeviceContext> = None;
                        let feature_levels = [D3D_FEATURE_LEVEL_11_0];
                        D3D11CreateDevice(
                            &adapter,
                            D3D_DRIVER_TYPE_UNKNOWN,
                            windows::Win32::Foundation::HMODULE::default(),
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            Some(&feature_levels),
                            D3D11_SDK_VERSION,
                            Some(&mut device),
                            None,
                            Some(&mut context),
                        )
                        .context("D3D11CreateDevice failed")?;
                        let device = device.context("D3D11 device missing")?;
                        let context = context.context("D3D11 context missing")?;
                        let dupl = output1
                            .DuplicateOutput(&device)
                            .context("IDXGIOutput1::DuplicateOutput failed")?;
                        return Ok(Self {
                            device,
                            context,
                            dupl,
                            staging: None,
                            staging_dims: (0, 0),
                            origin_x: r.left,
                            origin_y: r.top,
                            width: ow,
                            height: oh,
                            has_frame: false,
                            last_frame: None,
                        });
                    }
                }
            }
            bail!(
                "no DXGI output matching ({target_x},{target_y} {target_w}x{target_h})"
            );
        }
    }

    fn ensure_staging(&mut self, w: u32, h: u32) -> Result<&ID3D11Texture2D> {
        if self.staging.is_none() || self.staging_dims != (w, h) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .context("CreateTexture2D(staging) failed")?;
            }
            self.staging = tex;
            self.staging_dims = (w, h);
        }
        self.staging.as_ref().context("staging texture missing")
    }

    fn acquire(
        &mut self,
        timeout_ms: u32,
        cursor_metadata: bool,
        cursor_out: &mut CursorPoll,
        cursor_buf: &mut Vec<u8>,
    ) -> Result<(Option<ff::frame::Video>, bool)> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            match self.dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    return Ok((None, false));
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    bail!("DXGI_ERROR_ACCESS_LOST");
                }
                Err(e) => return Err(anyhow::anyhow!("AcquireNextFrame failed: {e}")),
            }

            struct FrameRelease(IDXGIOutputDuplication);
            impl Drop for FrameRelease {
                fn drop(&mut self) {
                    unsafe {
                        let _ = self.0.ReleaseFrame();
                    }
                }
            }
            let _release = FrameRelease(self.dupl.clone());

            if cursor_metadata {
                if info.LastMouseUpdateTime != 0 {
                    let px = self.origin_x + info.PointerPosition.Position.x;
                    let py = self.origin_y + info.PointerPosition.Position.y;
                    let visible = info.PointerPosition.Visible.as_bool();
                    cursor_out.pos = Some((px, py, visible));
                }
                if info.PointerShapeBufferSize > 0 {
                    let sz = info.PointerShapeBufferSize as usize;
                    if cursor_buf.len() < sz {
                        cursor_buf.resize(sz, 0);
                    }
                    let mut required = 0u32;
                    let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                    if self
                        .dupl
                        .GetFramePointerShape(
                            cursor_buf.len() as u32,
                            cursor_buf.as_mut_ptr().cast(),
                            &mut required,
                            &mut shape_info,
                        )
                        .is_ok()
                    {
                        cursor_out.shape = Some(dxgi_pointer_to_shape(
                            &cursor_buf[..required as usize],
                            &shape_info,
                        ));
                    }
                }
            }

            let desktop_dirty = info.LastPresentTime != 0 || !self.has_frame;
            if !desktop_dirty {
                return Ok((None, false));
            }

            let res = resource.context("AcquireNextFrame returned null resource")?;
            let src_tex: ID3D11Texture2D = res.cast().context("DXGI resource -> ID3D11Texture2D")?;
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            src_tex.GetDesc(&mut src_desc);
            let w = (src_desc.Width & !1).max(2);
            let h = (src_desc.Height & !1).max(2);
            let staging = self.ensure_staging(src_desc.Width, src_desc.Height)?.clone();
            self.context.CopyResource(&staging, &src_tex);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("ID3D11DeviceContext::Map(staging) failed")?;

            let mut frame = ff::frame::Video::new(ff::format::Pixel::BGRA, w, h);
            let dst_stride = frame.stride(0);
            let dst_data = frame.data_mut(0);
            let src_stride = mapped.RowPitch as usize;
            let row_bytes = (w as usize) * 4;
            let src_base = mapped.pData as *const u8;
            for y in 0..h as usize {
                ptr::copy_nonoverlapping(
                    src_base.add(y * src_stride),
                    dst_data.as_mut_ptr().add(y * dst_stride),
                    row_bytes,
                );
            }
            self.context.Unmap(&staging, 0);
            self.has_frame = true;

            // Keep a ref-counted copy so static timeout polls can return a cached frame if needed.
            let mut cached = ff::frame::Video::empty();
            if ff::ffi::av_frame_ref(cached.as_mut_ptr(), frame.as_ptr()) >= 0 {
                self.last_frame = Some(cached);
            }
            Ok((Some(frame), true))
        }
    }
}

type SharedDxgiKey = (String, i32, i32, u32, u32);

struct SharedDxgiInner {
    key: SharedDxgiKey,
    dupl: DxgiOutputDupl,
    frame_gen: u64,
    last_poll: Instant,
    cursor_gen: u64,
    last_cursor_pos: Option<(i32, i32, bool)>,
    last_cursor_shape: Option<CursorShapeData>,
    cursor_buf: Vec<u8>,
    poisoned: bool,
}

fn shared_dxgi_registry() -> &'static Mutex<HashMap<SharedDxgiKey, Weak<Mutex<SharedDxgiInner>>>> {
    static REG: OnceLock<Mutex<HashMap<SharedDxgiKey, Weak<Mutex<SharedDxgiInner>>>>> =
        OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Process-wide shared wrapper around [`DxgiOutputDupl`] keyed by `(desktop, x, y, w, h)`.
///
/// Windows allows only one `IDXGIOutputDuplication` per output per process. Sharing it via
/// zero-copy `av_frame_ref` lets multiple concurrent viewers with divergent encoders/bitrates
/// stay on full DXGI Desktop Duplication instead of falling back to GDI BitBlt.
struct SharedDxgiDupl {
    inner: Arc<Mutex<SharedDxgiInner>>,
    width: u32,
    height: u32,
    seen_frame_gen: u64,
    seen_cursor_gen: u64,
}

impl SharedDxgiDupl {
    fn open_for_rect(
        desktop_name: &str,
        target_x: i32,
        target_y: i32,
        target_w: u32,
        target_h: u32,
    ) -> Result<Self> {
        let key: SharedDxgiKey = (
            desktop_name.to_owned(),
            target_x,
            target_y,
            target_w,
            target_h,
        );
        {
            let mut reg = shared_dxgi_registry().lock().unwrap();
            if let Some(weak) = reg.get(&key)
                && let Some(existing) = weak.upgrade()
            {
                let guard = existing.lock().unwrap();
                if !guard.poisoned {
                    let width = guard.dupl.width;
                    let height = guard.dupl.height;
                    drop(guard);
                    return Ok(Self {
                        inner: existing,
                        width,
                        height,
                        seen_frame_gen: 0,
                        seen_cursor_gen: 0,
                    });
                }
            }
            reg.remove(&key);
        }

        let dupl = DxgiOutputDupl::open_for_rect(target_x, target_y, target_w, target_h)?;
        let width = dupl.width;
        let height = dupl.height;
        let inner = Arc::new(Mutex::new(SharedDxgiInner {
            key: key.clone(),
            dupl,
            frame_gen: 0,
            last_poll: Instant::now() - Duration::from_secs(1),
            cursor_gen: 0,
            last_cursor_pos: None,
            last_cursor_shape: None,
            cursor_buf: Vec::new(),
            poisoned: false,
        }));
        shared_dxgi_registry()
            .lock()
            .unwrap()
            .insert(key, Arc::downgrade(&inner));
        Ok(Self {
            inner,
            width,
            height,
            seen_frame_gen: 0,
            seen_cursor_gen: 0,
        })
    }

    fn acquire(
        &mut self,
        timeout_ms: u32,
        cursor_metadata: bool,
        cursor_out: &mut CursorPoll,
    ) -> Result<(Option<ff::frame::Video>, bool)> {
        let mut inner = self.inner.lock().unwrap();
        if inner.poisoned {
            bail!("DXGI_ERROR_ACCESS_LOST");
        }

        // Fast path: another concurrent viewer already captured a fresher DXGI frame.
        if inner.frame_gen > self.seen_frame_gen {
            self.seen_frame_gen = inner.frame_gen;
            if cursor_metadata && inner.cursor_gen > self.seen_cursor_gen {
                self.seen_cursor_gen = inner.cursor_gen;
                cursor_out.pos = inner.last_cursor_pos;
                cursor_out.shape = inner.last_cursor_shape.clone();
            }
            if let Some(cached) = &inner.dupl.last_frame {
                let mut out = ff::frame::Video::empty();
                unsafe {
                    ensure!(
                        ff::ffi::av_frame_ref(out.as_mut_ptr(), cached.as_ptr()) >= 0,
                        "av_frame_ref shared DXGI frame failed"
                    );
                }
                return Ok((Some(out), true));
            }
        }

        // Avoid redundant AcquireNextFrame calls within the same ~2 ms slice when shared.
        if Arc::strong_count(&self.inner) > 1
            && inner.dupl.has_frame
            && inner.last_poll.elapsed() < Duration::from_millis(2)
        {
            if cursor_metadata && inner.cursor_gen > self.seen_cursor_gen {
                self.seen_cursor_gen = inner.cursor_gen;
                cursor_out.pos = inner.last_cursor_pos;
                cursor_out.shape = inner.last_cursor_shape.clone();
            }
            return Ok((None, false));
        }

        let mut tmp_cursor = CursorPoll::default();
        let inner_ref = &mut *inner;
        match inner_ref.dupl.acquire(
            timeout_ms,
            cursor_metadata,
            &mut tmp_cursor,
            &mut inner_ref.cursor_buf,
        ) {
            Ok((frame_opt, dirty)) => {
                inner_ref.last_poll = Instant::now();
                if tmp_cursor.pos.is_some() || tmp_cursor.shape.is_some() {
                    if let Some(pos) = tmp_cursor.pos {
                        inner_ref.last_cursor_pos = Some(pos);
                    }
                    if let Some(ref shape) = tmp_cursor.shape {
                        inner_ref.last_cursor_shape = Some(shape.clone());
                    }
                    inner_ref.cursor_gen = inner_ref.cursor_gen.wrapping_add(1);
                }
                if cursor_metadata {
                    if inner_ref.cursor_gen > self.seen_cursor_gen {
                        self.seen_cursor_gen = inner_ref.cursor_gen;
                        cursor_out.pos = inner_ref.last_cursor_pos;
                        cursor_out.shape = inner_ref.last_cursor_shape.clone();
                    } else {
                        if tmp_cursor.pos.is_some() {
                            cursor_out.pos = tmp_cursor.pos;
                        }
                        if tmp_cursor.shape.is_some() {
                            cursor_out.shape = tmp_cursor.shape;
                        }
                    }
                }
                if dirty {
                    inner_ref.frame_gen = inner_ref.frame_gen.wrapping_add(1);
                    self.seen_frame_gen = inner_ref.frame_gen;
                }
                Ok((frame_opt, dirty))
            }
            Err(e) => {
                inner_ref.poisoned = true;
                let key = inner_ref.key.clone();
                drop(inner);
                shared_dxgi_registry().lock().unwrap().remove(&key);
                Err(e)
            }
        }
    }

    fn cached_frame(&self) -> Result<Option<ff::frame::Video>> {
        let inner = self.inner.lock().unwrap();
        if let Some(cached) = &inner.dupl.last_frame {
            let mut out = ff::frame::Video::empty();
            unsafe {
                ensure!(
                    ff::ffi::av_frame_ref(out.as_mut_ptr(), cached.as_ptr()) >= 0,
                    "av_frame_ref cached DXGI frame failed"
                );
            }
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }
}

impl Drop for SharedDxgiInner {
    fn drop(&mut self) {
        if let Ok(mut reg) = shared_dxgi_registry().try_lock() {
            if let Some(w) = reg.get(&self.key)
                && w.strong_count() == 0
            {
                reg.remove(&self.key);
            }
        }
    }
}

fn dxgi_pointer_to_shape(buf: &[u8], info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO) -> CursorShapeData {
    let w = info.Width as usize;
    let pitch = info.Pitch as usize;
    let xhot = info.HotSpot.x;
    let yhot = info.HotSpot.y;
    let ty = info.Type;
    if ty == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
        let h = info.Height as usize;
        CursorShapeData::from_pixels(w, h, xhot, yhot, |x, y| {
            let idx = y * pitch + x * 4;
            if idx + 3 >= buf.len() {
                return [0, 0, 0, 0];
            }
            let b = buf[idx];
            let g = buf[idx + 1];
            let r = buf[idx + 2];
            let a = buf[idx + 3];
            let pr = ((u16::from(r) * u16::from(a) + 127) / 255) as u8;
            let pg = ((u16::from(g) * u16::from(a) + 127) / 255) as u8;
            let pb = ((u16::from(b) * u16::from(a) + 127) / 255) as u8;
            [pr, pg, pb, a]
        })
    } else if ty == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
        let h = info.Height as usize;
        CursorShapeData::from_pixels(w, h, xhot, yhot, |x, y| {
            let idx = y * pitch + x * 4;
            if idx + 3 >= buf.len() {
                return [0, 0, 0, 0];
            }
            let b = buf[idx];
            let g = buf[idx + 1];
            let r = buf[idx + 2];
            let mask = buf[idx + 3];
            if mask != 0 && r == 0 && g == 0 && b == 0 {
                [0, 0, 0, 0]
            } else {
                [r, g, b, 255]
            }
        })
    } else if ty == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
        let h = (info.Height as usize) / 2;
        CursorShapeData::from_pixels(w, h, xhot, yhot, |x, y| {
            let byte_idx = x / 8;
            let bit = 0x80u8 >> (x % 8);
            let and_idx = y * pitch + byte_idx;
            let xor_idx = (y + h) * pitch + byte_idx;
            if xor_idx >= buf.len() {
                return [0, 0, 0, 0];
            }
            let and_set = (buf[and_idx] & bit) != 0;
            let xor_set = (buf[xor_idx] & bit) != 0;
            match (and_set, xor_set) {
                (false, false) => [0, 0, 0, 255],
                (false, true) => [255, 255, 255, 255],
                (true, false) => [0, 0, 0, 0],
                (true, true) => [255, 255, 255, 255],
            }
        })
    } else {
        CursorShapeData::hidden()
    }
}

struct GdiCaptureState {
    mem_dc: HDC,
    bitmap: HBITMAP,
    width: u32,
    height: u32,
    scratch: Vec<u8>,
}

unsafe impl Send for GdiCaptureState {}

impl GdiCaptureState {
    fn new(width: u32, height: u32) -> Result<Self> {
        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        unsafe {
            let screen_dc = GetDC(None);
            ensure!(!screen_dc.is_invalid(), "GetDC(NULL) failed");
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                ReleaseDC(None, screen_dc);
                bail!("CreateCompatibleDC failed");
            }
            let bitmap = CreateCompatibleBitmap(screen_dc, w as i32, h as i32);
            ReleaseDC(None, screen_dc);
            if bitmap.is_invalid() {
                let _ = DeleteDC(mem_dc);
                bail!("CreateCompatibleBitmap failed");
            }
            Ok(Self {
                mem_dc,
                bitmap,
                width: w,
                height: h,
                scratch: vec![0u8; (w as usize) * (h as usize) * 4],
            })
        }
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        if self.width == w && self.height == h {
            return Ok(());
        }
        *self = Self::new(w, h)?;
        Ok(())
    }

    fn capture_screen_rect(&mut self, x: i32, y: i32, width: u32, height: u32) -> Result<ff::frame::Video> {
        self.resize(width, height)?;
        unsafe {
            let screen_dc = GetDC(None);
            ensure!(!screen_dc.is_invalid(), "GetDC(NULL) failed");
            let old = SelectObject(self.mem_dc, HGDIOBJ(self.bitmap.0));
            let res = BitBlt(
                self.mem_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                Some(screen_dc),
                x,
                y,
                SRCCOPY,
            );
            SelectObject(self.mem_dc, old);
            ReleaseDC(None, screen_dc);
            res.context("BitBlt screen capture failed")?;
        }
        self.readback_frame()
    }

    fn capture_window(&mut self, hwnd: HWND) -> Result<ff::frame::Video> {
        let rect = window_bounds(hwnd);
        // Keep the capture bitmap locked to the encoder's configured dimensions; the host's
        // source-watcher detects window resizes and cleanly recreates the track + encoder.
        unsafe {
            let old = SelectObject(self.mem_dc, HGDIOBJ(self.bitmap.0));
            let ok = PrintWindow(hwnd, self.mem_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
            if !ok {
                let screen_dc = GetDC(None);
                if !screen_dc.is_invalid() {
                    let _ = BitBlt(
                        self.mem_dc,
                        0,
                        0,
                        self.width as i32,
                        self.height as i32,
                        Some(screen_dc),
                        rect.left,
                        rect.top,
                        SRCCOPY,
                    );
                    ReleaseDC(None, screen_dc);
                }
            }
            SelectObject(self.mem_dc, old);
        }
        self.readback_frame()
    }

    fn readback_frame(&mut self) -> Result<ff::frame::Video> {
        let w = self.width;
        let h = self.height;
        let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w as i32;
        bmi.bmiHeader.biHeight = -(h as i32); // top-down BGRA
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB.0;

        unsafe {
            let rows = GetDIBits(
                self.mem_dc,
                self.bitmap,
                0,
                h,
                Some(self.scratch.as_mut_ptr().cast()),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            ensure!(rows > 0, "GetDIBits failed");
        }

        let mut frame = ff::frame::Video::new(ff::format::Pixel::BGRA, w, h);
        let stride = frame.stride(0);
        let dst = frame.data_mut(0);
        let row_bytes = (w as usize) * 4;
        for y in 0..h as usize {
            dst[y * stride..y * stride + row_bytes]
                .copy_from_slice(&self.scratch[y * row_bytes..(y + 1) * row_bytes]);
        }
        Ok(frame)
    }
}

impl Drop for GdiCaptureState {
    fn drop(&mut self) {
        unsafe {
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            }
            if !self.mem_dc.is_invalid() {
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }
}

enum Win32CaptureKind {
    Dxgi {
        dupl: SharedDxgiDupl,
        pending_cursor: CursorPoll,
        last_shape: Option<CursorShapeData>,
        last_dirty: bool,
    },
    GdiScreen {
        gdi: GdiCaptureState,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
    GdiWindow {
        gdi: GdiCaptureState,
        hwnd: HWND,
    },
    /// Active desktop is currently inaccessible (e.g., UAC / Winlogon secure desktop without
    /// `NT AUTHORITY\SYSTEM`, or mid-desktop-switch fade). Keeps the stream alive without
    /// losing DXGI preference and recovers automatically as soon as the desktop is accessible.
    SecureDesktopWait {
        width: u32,
        height: u32,
    },
}

unsafe impl Send for Win32CaptureKind {}

pub struct Win32Capture {
    kind: Win32CaptureKind,
    desktop: ThreadDesktopTracker,
    current_desktop_name: String,
    prefer_dxgi: bool,
    force_dxgi: bool,
    last_dxgi_retry: Instant,
    last_desktop_poll: Instant,
    last_reopen_try: Instant,
    last_frame: Option<ff::frame::Video>,
    secure_desktop_warned: bool,
    cursor_metadata: bool,
    cursor_tracker: Option<CursorTracker>,
    source: Source,
    fps: u32,
}

impl Win32Capture {
    pub fn open(
        source: &Source,
        fps: u32,
        _gpu_mode: Option<CaptureMode>,
        requested: &str,
        _mirror_guard: bool,
        cursor_metadata: bool,
    ) -> Result<Self> {
        enable_per_monitor_dpi_awareness();
        let force_gdi = requested.eq_ignore_ascii_case("gdi");
        let force_dxgi = requested.eq_ignore_ascii_case("dxgi");
        let prefer_dxgi = !force_gdi && (source.kind == "screen" || source.kind == "layout");
        let desktop = ThreadDesktopTracker::new();
        let now = Instant::now();

        let mut cap = Self {
            kind: Win32CaptureKind::SecureDesktopWait {
                width: source.width,
                height: source.height,
            },
            desktop,
            current_desktop_name: "Default".into(),
            prefer_dxgi,
            force_dxgi,
            last_dxgi_retry: now,
            last_desktop_poll: now,
            last_reopen_try: now,
            last_frame: None,
            secure_desktop_warned: false,
            cursor_metadata,
            cursor_tracker: None,
            source: source.clone(),
            fps: fps.max(1),
        };

        match cap.desktop.sync() {
            InputDesktopState::SecureDesktopDenied => {
                cap.warn_secure_desktop_once();
                return Ok(cap);
            }
            InputDesktopState::Attached { name, .. } => {
                cap.current_desktop_name = name;
            }
        }

        cap.open_initial_backend()?;
        Ok(cap)
    }

    fn open_initial_backend(&mut self) -> Result<()> {
        if self.source.kind == "window" {
            let hwnd = HWND(self.source.id as usize as *mut _);
            let gdi = GdiCaptureState::new(self.source.width, self.source.height)?;
            self.kind = Win32CaptureKind::GdiWindow { gdi, hwnd };
        } else if self.prefer_dxgi {
            match SharedDxgiDupl::open_for_rect(
                &self.current_desktop_name,
                self.source.x,
                self.source.y,
                self.source.width,
                self.source.height,
            ) {
                Ok(dupl) => {
                    self.kind = Win32CaptureKind::Dxgi {
                        dupl,
                        pending_cursor: CursorPoll::default(),
                        last_shape: None,
                        last_dirty: true,
                    };
                }
                Err(e) if self.force_dxgi => return Err(e),
                Err(e) => {
                    eprintln!(
                        "DXGI Desktop Duplication unavailable ({e:#}); falling back to GDI BitBlt"
                    );
                    self.last_dxgi_retry = Instant::now();
                    self.kind = Win32CaptureKind::GdiScreen {
                        gdi: GdiCaptureState::new(self.source.width, self.source.height)?,
                        x: self.source.x,
                        y: self.source.y,
                        width: self.source.width,
                        height: self.source.height,
                    };
                }
            }
        } else {
            self.kind = Win32CaptureKind::GdiScreen {
                gdi: GdiCaptureState::new(self.source.width, self.source.height)?,
                x: self.source.x,
                y: self.source.y,
                width: self.source.width,
                height: self.source.height,
            };
        }

        self.sync_cursor_tracker();
        Ok(())
    }

    fn sync_cursor_tracker(&mut self) {
        if self.cursor_metadata && !matches!(self.kind, Win32CaptureKind::Dxgi { .. }) {
            if self.cursor_tracker.is_none() {
                self.cursor_tracker = CursorTracker::open().ok();
            }
        } else if matches!(self.kind, Win32CaptureKind::Dxgi { .. }) {
            self.cursor_tracker = None;
        }
    }

    fn warn_secure_desktop_once(&mut self) {
        if !self.secure_desktop_warned {
            self.secure_desktop_warned = true;
            eprintln!(
                "Secure desktop (UAC / Winlogon) active; holding stream until desktop returns \
                 (run `iroh-view service install` as Administrator to stream & control UAC prompts)"
            );
        }
    }

    fn enter_secure_wait(&mut self) {
        self.kind = Win32CaptureKind::SecureDesktopWait {
            width: self.source.width,
            height: self.source.height,
        };
    }

    /// Drop any existing desktop-bound handles and attempt to reopen the preferred capture
    /// backend on the thread's current Win32 desktop (`Default` or `Winlogon`).
    fn reopen_on_current_desktop(&mut self) {
        self.enter_secure_wait();
        self.last_reopen_try = Instant::now();
        if self.source.kind == "window" {
            let hwnd = HWND(self.source.id as usize as *mut _);
            if let Ok(gdi) = GdiCaptureState::new(self.source.width, self.source.height) {
                self.kind = Win32CaptureKind::GdiWindow { gdi, hwnd };
            }
        } else if self.prefer_dxgi {
            match SharedDxgiDupl::open_for_rect(
                &self.current_desktop_name,
                self.source.x,
                self.source.y,
                self.source.width,
                self.source.height,
            ) {
                Ok(dupl) => {
                    self.kind = Win32CaptureKind::Dxgi {
                        dupl,
                        pending_cursor: CursorPoll::default(),
                        last_shape: None,
                        last_dirty: true,
                    };
                }
                Err(_) => {
                    self.last_dxgi_retry = Instant::now();
                    if !self.force_dxgi
                        && let Ok(gdi) = GdiCaptureState::new(self.source.width, self.source.height)
                    {
                        self.kind = Win32CaptureKind::GdiScreen {
                            gdi,
                            x: self.source.x,
                            y: self.source.y,
                            width: self.source.width,
                            height: self.source.height,
                        };
                    }
                }
            }
        } else if let Ok(gdi) = GdiCaptureState::new(self.source.width, self.source.height) {
            self.kind = Win32CaptureKind::GdiScreen {
                gdi,
                x: self.source.x,
                y: self.source.y,
                width: self.source.width,
                height: self.source.height,
            };
        }
        self.sync_cursor_tracker();
    }

    fn cache_frame(&mut self, frame: &ff::frame::Video) {
        let mut cached = ff::frame::Video::empty();
        unsafe {
            if ff::ffi::av_frame_ref(cached.as_mut_ptr(), frame.as_ptr()) >= 0 {
                self.last_frame = Some(cached);
            }
        }
    }

    fn cached_or_blank_frame(&self) -> Result<CapturedFrame> {
        if let Some(cached) = &self.last_frame {
            let mut out = ff::frame::Video::empty();
            unsafe {
                if ff::ffi::av_frame_ref(out.as_mut_ptr(), cached.as_ptr()) >= 0 {
                    return Ok(CapturedFrame::Cpu(out));
                }
            }
        }
        let w = (self.source.width & !1).max(2);
        let h = (self.source.height & !1).max(2);
        let mut frame = ff::frame::Video::new(ff::format::Pixel::BGRA, w, h);
        let stride = frame.stride(0);
        let data = frame.data_mut(0);
        for y in 0..h as usize {
            let row = &mut data[y * stride..y * stride + (w as usize) * 4];
            for px in row.chunks_exact_mut(4) {
                px[0] = 22;
                px[1] = 18;
                px[2] = 18;
                px[3] = 255;
            }
        }
        Ok(CapturedFrame::Cpu(frame))
    }

    pub fn name(&self) -> &'static str {
        match self.kind {
            Win32CaptureKind::Dxgi { .. } => "DXGI Desktop Duplication",
            Win32CaptureKind::GdiScreen { .. } => "Win32 GDI BitBlt",
            Win32CaptureKind::GdiWindow { .. } => "Win32 PrintWindow",
            Win32CaptureKind::SecureDesktopWait { .. } => "Win32 Secure Desktop (waiting)",
        }
    }

    pub fn dimensions(&self) -> Option<(u32, u32)> {
        match &self.kind {
            Win32CaptureKind::GdiWindow { hwnd, .. } => {
                let r = window_bounds(*hwnd);
                let w = ((r.right - r.left).max(2) as u32) & !1;
                let h = ((r.bottom - r.top).max(2) as u32) & !1;
                Some((w, h))
            }
            Win32CaptureKind::Dxgi { dupl, .. } => Some((dupl.width & !1, dupl.height & !1)),
            Win32CaptureKind::GdiScreen { width, height, .. }
            | Win32CaptureKind::SecureDesktopWait { width, height } => Some((*width & !1, *height & !1)),
        }
    }

    pub fn frame(&mut self) -> Result<CapturedFrame> {
        // Always check whether the active Win32 input desktop changed (e.g. UAC / Winlogon).
        // When running as NT AUTHORITY\SYSTEM, this attaches our capture thread directly to
        // WinSta0\Winlogon so DXGI/GDI streams the UAC prompt live; when running as a regular
        // user, it transitions cleanly to SecureDesktopWait without killing the session.
        match self.desktop.sync() {
            InputDesktopState::SecureDesktopDenied => {
                self.warn_secure_desktop_once();
                self.enter_secure_wait();
                std::thread::sleep(Duration::from_millis(50));
                return self.cached_or_blank_frame();
            }
            InputDesktopState::Attached { name, switched } => {
                self.secure_desktop_warned = false;
                self.current_desktop_name = name.clone();
                if switched {
                    eprintln!("Capture thread switched to Win32 desktop '{name}'");
                    self.reopen_on_current_desktop();
                } else if matches!(self.kind, Win32CaptureKind::SecureDesktopWait { .. }) {
                    if self.last_reopen_try.elapsed() >= Duration::from_millis(150) {
                        self.reopen_on_current_desktop();
                    }
                } else if matches!(self.kind, Win32CaptureKind::GdiScreen { .. })
                    && self.prefer_dxgi
                    && self.last_dxgi_retry.elapsed() >= Duration::from_millis(500)
                {
                    self.last_dxgi_retry = Instant::now();
                    if let Ok(dupl) = SharedDxgiDupl::open_for_rect(
                        &self.current_desktop_name,
                        self.source.x,
                        self.source.y,
                        self.source.width,
                        self.source.height,
                    ) {
                        eprintln!("Recovered DXGI Desktop Duplication on desktop '{name}'");
                        self.kind = Win32CaptureKind::Dxgi {
                            dupl,
                            pending_cursor: CursorPoll::default(),
                            last_shape: None,
                            last_dirty: true,
                        };
                        self.sync_cursor_tracker();
                    }
                }
            }
        }

        let timeout_ms = (1000 / self.fps.max(1)).clamp(4, 33);
        let outcome = match &mut self.kind {
            Win32CaptureKind::Dxgi {
                dupl,
                pending_cursor,
                last_shape,
                last_dirty,
            } => {
                match dupl.acquire(timeout_ms, self.cursor_metadata, pending_cursor) {
                    Ok((Some(frame), dirty)) => {
                        *last_dirty = dirty;
                        if let Some(s) = &pending_cursor.shape {
                            *last_shape = Some(s.clone());
                        }
                        Ok(Some(frame))
                    }
                    Ok((None, _)) => {
                        *last_dirty = false;
                        if let Some(s) = &pending_cursor.shape {
                            *last_shape = Some(s.clone());
                        }
                        if let Some(out) = dupl.cached_frame()? {
                            Ok(Some(out))
                        } else {
                            // First frame on a fresh desktop before any DWM present: snapshot via GDI.
                            let snap = GdiCaptureState::new(self.source.width, self.source.height)
                                .and_then(|mut gdi| {
                                    gdi.capture_screen_rect(
                                        self.source.x,
                                        self.source.y,
                                        self.source.width,
                                        self.source.height,
                                    )
                                });
                            match snap {
                                Ok(f) => Ok(Some(f)),
                                Err(_) => Ok(None),
                            }
                        }
                    }
                    Err(e) => Err(e),
                }
            }
            Win32CaptureKind::GdiScreen {
                gdi,
                x,
                y,
                width,
                height,
            } => gdi.capture_screen_rect(*x, *y, *width, *height).map(Some),
            Win32CaptureKind::GdiWindow { gdi, hwnd } => gdi.capture_window(*hwnd).map(Some),
            Win32CaptureKind::SecureDesktopWait { .. } => {
                std::thread::sleep(Duration::from_millis(50));
                return self.cached_or_blank_frame();
            }
        };

        match outcome {
            Ok(Some(frame)) => {
                self.cache_frame(&frame);
                Ok(CapturedFrame::Cpu(frame))
            }
            Ok(None) => self.cached_or_blank_frame(),
            Err(e) => {
                // Capture failed (typically DXGI_ERROR_ACCESS_LOST or GDI ERROR_INVALID_HANDLE
                // during a UAC / Winlogon desktop transition or display mode change). Drop old
                // desktop handles, re-sync the thread desktop, and recover without killing the
                // stream or permanently discarding DXGI.
                self.enter_secure_wait();
                match self.desktop.sync() {
                    InputDesktopState::SecureDesktopDenied => {
                        self.warn_secure_desktop_once();
                        std::thread::sleep(Duration::from_millis(50));
                        self.cached_or_blank_frame()
                    }
                    InputDesktopState::Attached { name, switched } => {
                        if switched {
                            eprintln!(
                                "Capture recovered after desktop switch to '{name}' ({e:#})"
                            );
                        }
                        self.reopen_on_current_desktop();
                        if let Win32CaptureKind::GdiScreen {
                            gdi,
                            x,
                            y,
                            width,
                            height,
                        } = &mut self.kind
                            && let Ok(f) = gdi.capture_screen_rect(*x, *y, *width, *height)
                        {
                            self.cache_frame(&f);
                            return Ok(CapturedFrame::Cpu(f));
                        }
                        std::thread::sleep(Duration::from_millis(25));
                        self.cached_or_blank_frame()
                    }
                }
            }
        }
    }

    pub fn take_damage(&mut self) -> Option<DamagePoll> {
        let now = Instant::now();
        match &self.kind {
            Win32CaptureKind::Dxgi { last_dirty, .. } => {
                let mut dirty = *last_dirty;
                if !dirty && now.duration_since(self.last_desktop_poll) >= Duration::from_millis(100) {
                    self.last_desktop_poll = now;
                    if self.desktop.input_desktop_differs() {
                        dirty = true;
                    }
                }
                Some(DamagePoll {
                    dirty,
                    settling: false,
                })
            }
            Win32CaptureKind::SecureDesktopWait { .. } => {
                let mut dirty = false;
                if now.duration_since(self.last_desktop_poll) >= Duration::from_millis(100) {
                    self.last_desktop_poll = now;
                    if matches!(self.desktop.sync(), InputDesktopState::Attached { .. }) {
                        dirty = true;
                    }
                }
                Some(DamagePoll {
                    dirty,
                    settling: false,
                })
            }
            Win32CaptureKind::GdiScreen { .. } | Win32CaptureKind::GdiWindow { .. } => None,
        }
    }

    pub fn reset_cursor(&mut self) {
        if let Win32CaptureKind::Dxgi { last_shape, .. } = &mut self.kind {
            *last_shape = None;
        }
        if let Some(t) = &mut self.cursor_tracker {
            t.reset();
        }
    }

    pub fn current_cursor_shape(&self) -> Option<CursorShapeData> {
        match &self.kind {
            Win32CaptureKind::Dxgi { last_shape, .. } => last_shape.clone(),
            _ => None,
        }
    }

    pub fn poll_cursor(&mut self, source: &Source) -> Option<CursorPoll> {
        match &mut self.kind {
            Win32CaptureKind::Dxgi { pending_cursor, .. } => {
                if pending_cursor.shape.is_some() || pending_cursor.pos.is_some() {
                    Some(std::mem::take(pending_cursor))
                } else {
                    None
                }
            }
            Win32CaptureKind::SecureDesktopWait { .. } => None,
            _ => self
                .cursor_tracker
                .as_mut()
                .and_then(|t| t.poll(std::slice::from_ref(source)).ok()),
        }
    }
}

// ============================================================================
// Input Injection (`Win32InputSink`)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum TouchContactState {
    Down,
    Active,
    Up,
    Canceled,
}

struct ActiveTouch {
    x: i32,
    y: i32,
    major: u32,
    minor: u32,
    orientation: i32,
    pressure: u16,
    state: TouchContactState,
}

pub struct Win32InputSink {
    desktop: ThreadDesktopTracker,
    screen_locked: bool,
    last_desktop_sync: Instant,
    pressed_keys: HashSet<u64>,
    pressed_buttons: HashSet<u32>,
    touch_initialized: bool,
    touches: HashMap<i32, ActiveTouch>,
    warned_access_denied: bool,
}

impl Win32InputSink {
    pub fn open() -> Result<Self> {
        enable_per_monitor_dpi_awareness();
        let mut desktop = ThreadDesktopTracker::new();
        let _ = desktop.sync();
        Ok(Self {
            desktop,
            screen_locked: false,
            last_desktop_sync: Instant::now(),
            pressed_keys: HashSet::new(),
            pressed_buttons: HashSet::new(),
            touch_initialized: false,
            touches: HashMap::new(),
            warned_access_denied: false,
        })
    }

    pub fn set_stream_status(&mut self, status: &StreamStatus) {
        self.screen_locked = matches!(status, StreamStatus::ScreenLocked { .. });
        let _ = self.desktop.sync();
        self.last_desktop_sync = Instant::now();
    }

    fn sync_desktop_if_needed(&mut self, force: bool) -> bool {
        if force
            || self.screen_locked
            || self.last_desktop_sync.elapsed() >= Duration::from_millis(200)
        {
            self.last_desktop_sync = Instant::now();
            matches!(
                self.desktop.sync(),
                InputDesktopState::Attached { switched: true, .. }
            )
        } else {
            false
        }
    }

    fn send_inputs(&mut self, inputs: &[INPUT]) {
        if inputs.is_empty() {
            return;
        }
        self.sync_desktop_if_needed(false);
        let mut sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 && self.sync_desktop_if_needed(true) {
            sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        }
        if sent > 0 {
            self.warned_access_denied = false;
        } else if !self.warned_access_denied {
            self.warned_access_denied = true;
            eprintln!(
                "Note: Win32 SendInput returned 0 (target window may be elevated/UAC or on secure desktop; \
                 run `iroh-view service install` as Administrator to control UAC/elevated windows)"
            );
        }
    }

    fn global_coords(source_id: u64, x: i32, y: i32, sources: &[Source]) -> (i32, i32) {
        if let Some(src) = sources.iter().find(|s| s.id == source_id) {
            if src.kind == "window" {
                let r = window_bounds(HWND(src.id as usize as *mut _));
                return (r.left + x, r.top + y);
            }
            return (src.x + x, src.y + y);
        }
        (x, y)
    }

    fn to_virtual_abs(gx: i32, gy: i32) -> (i32, i32) {
        let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(1);
        let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(1);
        let ax = (((i64::from(gx - vx) * 65535) + i64::from(vw / 2)) / i64::from(vw - 1).max(1))
            .clamp(0, 65535) as i32;
        let ay = (((i64::from(gy - vy) * 65535) + i64::from(vh / 2)) / i64::from(vh - 1).max(1))
            .clamp(0, 65535) as i32;
        (ax, ay)
    }

    fn inject_key(&mut self, keysym: u64, down: bool) {
        let Some(action) = keysym_to_win32(keysym) else {
            return;
        };
        let input = match action {
            Win32KeyAction::VkScan {
                vk,
                scancode,
                extended,
            } => {
                let mut flags = KEYBD_EVENT_FLAGS(0);
                if scancode != 0 {
                    flags |= KEYEVENTF_SCANCODE;
                }
                if extended {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if !down {
                    flags |= KEYEVENTF_KEYUP;
                }
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: if scancode != 0 {
                                VIRTUAL_KEY(0)
                            } else {
                                VIRTUAL_KEY(vk)
                            },
                            wScan: scancode,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                }
            }
            Win32KeyAction::Unicode(unit) => {
                let mut flags = KEYEVENTF_UNICODE;
                if !down {
                    flags |= KEYEVENTF_KEYUP;
                }
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                }
            }
        };
        self.send_inputs(&[input]);
    }

    fn inject_button(&mut self, button: u32, down: bool) {
        let (flags, data): (MOUSE_EVENT_FLAGS, u32) = match button {
            1 => (
                if down {
                    MOUSEEVENTF_LEFTDOWN
                } else {
                    MOUSEEVENTF_LEFTUP
                },
                0,
            ),
            2 => (
                if down {
                    MOUSEEVENTF_MIDDLEDOWN
                } else {
                    MOUSEEVENTF_MIDDLEUP
                },
                0,
            ),
            3 => (
                if down {
                    MOUSEEVENTF_RIGHTDOWN
                } else {
                    MOUSEEVENTF_RIGHTUP
                },
                0,
            ),
            4 if down => (MOUSEEVENTF_WHEEL, WHEEL_DELTA as u32),
            5 if down => (MOUSEEVENTF_WHEEL, (-WHEEL_DELTA) as u32),
            6 if down => (MOUSEEVENTF_HWHEEL, (-WHEEL_DELTA) as u32),
            7 if down => (MOUSEEVENTF_HWHEEL, WHEEL_DELTA as u32),
            8 => (
                if down {
                    MOUSEEVENTF_XDOWN
                } else {
                    MOUSEEVENTF_XUP
                },
                XBUTTON1_DATA,
            ),
            9 => (
                if down {
                    MOUSEEVENTF_XDOWN
                } else {
                    MOUSEEVENTF_XUP
                },
                XBUTTON2_DATA,
            ),
            _ => return,
        };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        self.send_inputs(&[input]);
    }

    fn flush_touch_frame(&mut self) {
        if self.touches.is_empty() {
            return;
        }
        self.sync_desktop_if_needed(false);
        if !self.touch_initialized {
            unsafe {
                if InitializeTouchInjection(16, TOUCH_FEEDBACK_DEFAULT).is_ok() {
                    self.touch_initialized = true;
                } else {
                    self.touches.clear();
                    return;
                }
            }
        }
        let mut contacts: Vec<POINTER_TOUCH_INFO> = Vec::with_capacity(self.touches.len());
        let mut to_remove = Vec::new();
        for (&id, t) in self.touches.iter_mut() {
            let flags = match t.state {
                TouchContactState::Canceled => {
                    to_remove.push(id);
                    POINTER_FLAG_UP | POINTER_FLAG_CANCELED
                }
                TouchContactState::Up => {
                    to_remove.push(id);
                    POINTER_FLAG_UP
                }
                TouchContactState::Down => {
                    t.state = TouchContactState::Active;
                    POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                }
                TouchContactState::Active => {
                    POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT
                }
            };
            let rx = (t.major.max(4) / 2) as i32;
            let ry = (t.minor.max(4) / 2) as i32;
            let mut info = POINTER_TOUCH_INFO::default();
            info.pointerInfo = POINTER_INFO {
                pointerType: windows::Win32::UI::WindowsAndMessaging::POINTER_INPUT_TYPE(
                    PT_TOUCH as i32,
                ),
                pointerId: id as u32,
                pointerFlags: flags,
                ptPixelLocation: POINT { x: t.x, y: t.y },
                ..Default::default()
            };
            info.touchMask =
                TOUCH_MASK_CONTACTAREA | TOUCH_MASK_ORIENTATION | TOUCH_MASK_PRESSURE;
            info.rcContact = RECT {
                left: t.x - rx,
                top: t.y - ry,
                right: t.x + rx,
                bottom: t.y + ry,
            };
            info.orientation = t.orientation.rem_euclid(360) as u32;
            info.pressure = u32::from(t.pressure).min(1024);
            contacts.push(info);
        }
        unsafe {
            let _ = InjectTouchInput(&contacts);
        }
        for id in to_remove {
            self.touches.remove(&id);
        }
    }

    pub fn apply(&mut self, input: &Input, sources: &[Source]) {
        match input {
            Input::Motion { source, x, y } => {
                let (gx, gy) = Self::global_coords(*source, *x, *y, sources);
                let (ax, ay) = Self::to_virtual_abs(gx, gy);
                let ev = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: ax,
                            dy: ay,
                            mouseData: 0,
                            dwFlags: MOUSEEVENTF_MOVE
                                | MOUSEEVENTF_ABSOLUTE
                                | MOUSEEVENTF_VIRTUALDESK,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                self.send_inputs(&[ev]);
            }
            Input::Button {
                source,
                button,
                down,
            } => {
                if let Some(src) = sources.iter().find(|s| s.id == *source && s.kind == "window")
                    && *down
                {
                    unsafe {
                        let _ = SetForegroundWindow(HWND(src.id as usize as *mut _));
                    }
                }
                if !matches!(button, 4 | 5 | 6 | 7) {
                    if *down {
                        self.pressed_buttons.insert(*button);
                    } else {
                        self.pressed_buttons.remove(button);
                    }
                }
                self.inject_button(*button, *down);
            }
            Input::Key {
                source,
                keysym,
                down,
            } => {
                if let Some(src) = sources.iter().find(|s| s.id == *source && s.kind == "window")
                    && *down
                {
                    unsafe {
                        let _ = SetForegroundWindow(HWND(src.id as usize as *mut _));
                    }
                }
                if *down {
                    self.pressed_keys.insert(*keysym);
                } else {
                    self.pressed_keys.remove(keysym);
                }
                self.inject_key(*keysym, *down);
            }
            Input::Touch {
                source,
                id,
                phase,
                x,
                y,
                major,
                minor,
                orientation,
                pressure,
            } => match phase {
                TouchPhase::Down => {
                    let (gx, gy) = Self::global_coords(*source, *x, *y, sources);
                    self.touches.insert(
                        *id,
                        ActiveTouch {
                            x: gx,
                            y: gy,
                            major: major.unwrap_or(10),
                            minor: minor.unwrap_or(10),
                            orientation: orientation.unwrap_or(0),
                            pressure: pressure.unwrap_or(512),
                            state: TouchContactState::Down,
                        },
                    );
                }
                TouchPhase::Motion => {
                    let (gx, gy) = Self::global_coords(*source, *x, *y, sources);
                    if let Some(t) = self.touches.get_mut(id) {
                        t.x = gx;
                        t.y = gy;
                        if let Some(m) = major {
                            t.major = *m;
                        }
                        if let Some(m) = minor {
                            t.minor = *m;
                        }
                        if let Some(o) = orientation {
                            t.orientation = *o;
                        }
                        if let Some(p) = pressure {
                            t.pressure = *p;
                        }
                    }
                }
                TouchPhase::Up => {
                    if let Some(t) = self.touches.get_mut(id) {
                        t.state = TouchContactState::Up;
                    }
                }
                TouchPhase::Cancel => {
                    for t in self.touches.values_mut() {
                        t.state = TouchContactState::Canceled;
                    }
                    self.flush_touch_frame();
                }
                TouchPhase::Frame => self.flush_touch_frame(),
            },
            Input::ReleaseAll => {
                let keys: Vec<u64> = self.pressed_keys.drain().collect();
                for sym in keys {
                    self.inject_key(sym, false);
                }
                let buttons: Vec<u32> = self.pressed_buttons.drain().collect();
                for btn in buttons {
                    self.inject_button(btn, false);
                }
                for t in self.touches.values_mut() {
                    t.state = TouchContactState::Canceled;
                }
                self.flush_touch_frame();
            }
            Input::GamepadConnect { .. }
            | Input::GamepadState { .. }
            | Input::GamepadDisconnect { .. } => {}
        }
    }
}

impl Drop for Win32InputSink {
    fn drop(&mut self) {
        self.apply(&Input::ReleaseAll, &[]);
    }
}

// ============================================================================
// Animated Win32 E2E Test Fixture (`iroh-view fixture`)
// ============================================================================

#[derive(Default, Serialize)]
struct FixtureReport {
    windows: Vec<u64>,
    motion_events: u64,
    button_events: u64,
    wheel_events: u64,
    key_events: u64,
    last_vk: u32,
}

static mut FIXTURE_REPORT_PTR: *mut FixtureReport = ptr::null_mut();

unsafe extern "system" fn fixture_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if !FIXTURE_REPORT_PTR.is_null() {
            let rep = &mut *FIXTURE_REPORT_PTR;
            match msg {
                WM_MOUSEMOVE => rep.motion_events += 1,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => rep.button_events += 1,
                WM_MOUSEWHEEL => rep.wheel_events += 1,
                WM_KEYDOWN => {
                    rep.key_events += 1;
                    rep.last_vk = wparam.0 as u32;
                }
                WM_CLOSE => {
                    PostQuitMessage(0);
                    return LRESULT(0);
                }
                WM_DESTROY => {
                    PostQuitMessage(0);
                    return LRESULT(0);
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

pub fn fixture(
    count: u32,
    report: Option<PathBuf>,
    duration: u64,
    _parent: Option<u64>,
    _stress: bool,
) -> Result<()> {
    enable_per_monitor_dpi_awareness();
    let count = count.clamp(1, 4);
    let class_name = to_wide_null("IrohViewFixture");
    let hinstance = unsafe { GetModuleHandleW(None)? };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(fixture_wndproc),
        hInstance: hinstance.into(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let mut rep = FixtureReport::default();
    let mut hwnds = Vec::new();
    for i in 0..count {
        let title = to_wide_null(&format!("IrohView Fixture {}", i + 1));
        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                80 + (i as i32) * 440,
                80,
                420,
                320,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .context("CreateWindowExW(fixture) failed")?
        };
        rep.windows.push(hwnd.0 as usize as u64);
        hwnds.push(hwnd);
    }
    println!("{}", serde_json::to_string(&rep.windows)?);

    unsafe {
        FIXTURE_REPORT_PTR = &mut rep as *mut FixtureReport;
    }

    let start = Instant::now();
    let end = start + Duration::from_secs(duration);
    let mut tick: u32 = 0;
    let mut msg = MSG::default();

    while Instant::now() < end {
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
            if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                break;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        tick = tick.wrapping_add(1);
        for (idx, &hwnd) in hwnds.iter().enumerate() {
            unsafe {
                let hdc = GetDC(Some(hwnd));
                if !hdc.is_invalid() {
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    let bg = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x0024_1812));
                    let _ = FillRect(hdc, &rc, bg);
                    let _ = DeleteObject(HGDIOBJ(bg.0));

                    let w = (rc.right - rc.left).max(60);
                    let h = (rc.bottom - rc.top).max(60);
                    let mx = ((tick as i32 * 7 + (idx as i32) * 53) % (w - 40).max(1)).max(0);
                    let my = ((tick as i32 * 5 + (idx as i32) * 37) % (h - 40).max(1)).max(0);
                    let marker_rc = RECT {
                        left: mx,
                        top: my,
                        right: mx + 40,
                        bottom: my + 40,
                    };
                    // Bright red marker (COLORREF is 0x00BBGGRR -> 0x000000FF = pure red)
                    let fg = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x0000_00ff));
                    let _ = FillRect(hdc, &marker_rc, fg);
                    let _ = DeleteObject(HGDIOBJ(fg.0));
                    ReleaseDC(Some(hwnd), hdc);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(16));
    }

    unsafe {
        FIXTURE_REPORT_PTR = ptr::null_mut();
        for hwnd in hwnds {
            let _ = DestroyWindow(hwnd);
        }
    }
    if let Some(path) = report {
        std::fs::write(path, serde_json::to_vec_pretty(&rep)?)?;
    }
    let _ = (HICON::default(), CW_USEDEFAULT, WM_PAINT);
    Ok(())
}
