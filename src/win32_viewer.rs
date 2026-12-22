//! Native Windows viewer window (`Win32Window`) backed by Win32 `CreateWindowExW` + WGL OpenGL
//! (`glow::Context`), Per-Monitor DPI v2, `WDA_EXCLUDEFROMCAPTURE` hall-of-mirrors protection,
//! hardware `HCURSOR` remote cursors, borderless fullscreen, `ClipCursor` + `WH_KEYBOARD_LL`
//! system-key grab, `WM_POINTER*` multitouch, and `CreateEventW` + `MsgWaitForMultipleObjects`
//! zero-polling wakeups.

#![cfg(windows)]

use crate::{
    protocol::TouchPhase,
    win32_desktop::{enable_per_monitor_dpi_awareness, to_wide_null},
    win32_keymap::vk_to_keysym,
    window_event::{MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_SUPER, WindowEvent},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    cell::RefCell,
    ffi::{CStr, CString, c_int, c_void},
    path::PathBuf,
    ptr,
    sync::atomic::{AtomicIsize, Ordering},
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, FreeLibrary, HANDLE, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, ClientToScreen, CreateCompatibleBitmap,
                CreateDIBSection, DIB_RGB_COLORS, DeleteObject, GetDC, GetMonitorInfoW, HBITMAP,
                HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, ReleaseDC,
                ScreenToClient,
            },
            OpenGL::{
                ChoosePixelFormat, HGLRC, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW, PFD_MAIN_PLANE,
                PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA, PIXELFORMATDESCRIPTOR, SetPixelFormat,
                SwapBuffers,
            },
        },
        System::{
            LibraryLoader::{
                GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32,
                LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
            },
            Threading::{CreateEventW, SetEvent},
        },
        UI::{
            Controls::WM_MOUSELEAVE,
            HiDpi::GetDpiForWindow,
            Input::{
                KeyboardAndMouse::{
                    GetKeyState, GetKeyboardLayout, GetKeyboardState, MAPVK_VSC_TO_VK_EX,
                    MapVirtualKeyW, TME_LEAVE, TRACKMOUSEEVENT, ToUnicodeEx, TrackMouseEvent,
                    VK_CAPITAL, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
                },
                Pointer::{GetPointerInfo, GetPointerTouchInfo, POINTER_INFO, POINTER_TOUCH_INFO},
            },
            WindowsAndMessaging::{
                CS_HREDRAW, CS_OWNDC, CS_VREDRAW, CallNextHookEx, ClipCursor, CreateIconIndirect,
                CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW,
                GWL_STYLE, GWLP_USERDATA, GetClientRect, GetMessageTime, GetWindowLongPtrW,
                GetWindowLongW, GetWindowPlacement, HCURSOR, HHOOK, HWND_TOP, ICONINFO, IDC_ARROW,
                IDC_HAND, KBDLLHOOKSTRUCT, LoadCursorW, MSG, MsgWaitForMultipleObjects, PM_REMOVE,
                PeekMessageW, QS_ALLINPUT, RegisterClassExW, SIZE_MINIMIZED, SWP_FRAMECHANGED,
                SWP_NOOWNERZORDER, SetCursor, SetWindowDisplayAffinity, SetWindowLongPtrW,
                SetWindowLongW, SetWindowPlacement, SetWindowPos, SetWindowsHookExW, ShowCursor,
                ShowWindow, UnhookWindowsHookEx, WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL,
                WINDOWPLACEMENT, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_KEYDOWN, WM_KEYUP,
                WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
                WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_POINTERCAPTURECHANGED,
                WM_POINTERDOWN, WM_POINTERUP, WM_POINTERUPDATE, WM_RBUTTONDOWN, WM_RBUTTONUP,
                WM_SETCURSOR, WM_SETFOCUS, WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
                WM_XBUTTONUP, WNDCLASSEXW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
            },
        },
    },
    core::{PCSTR, PCWSTR},
};

const WGL_CONTEXT_MAJOR_VERSION_ARB: c_int = 0x2091;
const WGL_CONTEXT_MINOR_VERSION_ARB: c_int = 0x2092;
const WGL_CONTEXT_PROFILE_MASK_ARB: c_int = 0x9126;
const WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB: c_int = 0x0000_0002;
const HTCLIENT_LPARAM: u16 = 1;
const WHEEL_DELTA: i32 = 120;
const PT_TOUCH: i32 = 2;

type FnWglCreateContextAttribsArb =
    unsafe extern "system" fn(HDC, HGLRC, *const c_int) -> HGLRC;
type FnWglSwapIntervalExt = unsafe extern "system" fn(c_int) -> i32;
type FnWglChoosePixelFormat =
    unsafe extern "system" fn(HDC, *const PIXELFORMATDESCRIPTOR) -> c_int;
type FnWglSetPixelFormat =
    unsafe extern "system" fn(HDC, c_int, *const PIXELFORMATDESCRIPTOR) -> i32;
type FnWglCreateContext = unsafe extern "system" fn(HDC) -> HGLRC;
type FnWglMakeCurrent = unsafe extern "system" fn(HDC, HGLRC) -> i32;
type FnWglDeleteContext = unsafe extern "system" fn(HGLRC) -> i32;
type FnWglGetProcAddress = unsafe extern "system" fn(PCSTR) -> *const c_void;
type FnWglSwapBuffers = unsafe extern "system" fn(HDC) -> i32;

struct WglApi {
    module: HMODULE,
    make_current: FnWglMakeCurrent,
    delete_context: FnWglDeleteContext,
    get_proc_address: FnWglGetProcAddress,
    swap_buffers: FnWglSwapBuffers,
}

impl WglApi {
    unsafe fn load_proc(&self, name: &CStr) -> *const c_void {
        unsafe {
            let p = (self.get_proc_address)(PCSTR(name.as_ptr().cast()));
            let addr = p as usize;
            if addr > 3 && addr != usize::MAX {
                return p;
            }
            GetProcAddress(self.module, PCSTR(name.as_ptr().cast()))
                .map_or(ptr::null(), |f| f as *const c_void)
        }
    }

    unsafe fn has_shaders(&self) -> bool {
        unsafe { !self.load_proc(c"glCreateProgram").is_null() }
    }
}

unsafe extern "system" fn sys_wgl_swap_buffers(hdc: HDC) -> i32 {
    i32::from(unsafe { SwapBuffers(hdc) }.is_ok())
}

unsafe fn load_wgl_api(module: HMODULE, use_gdi_swap: bool) -> Option<(WglApi, FnWglCreateContext)> {
    unsafe {
        let load = |sym: &CStr| GetProcAddress(module, PCSTR(sym.as_ptr().cast()));
        let create_ctx: FnWglCreateContext = std::mem::transmute(load(c"wglCreateContext")?);
        let make_current: FnWglMakeCurrent = std::mem::transmute(load(c"wglMakeCurrent")?);
        let delete_context: FnWglDeleteContext = std::mem::transmute(load(c"wglDeleteContext")?);
        let get_proc_address: FnWglGetProcAddress =
            std::mem::transmute(load(c"wglGetProcAddress")?);
        let swap_buffers: FnWglSwapBuffers = if use_gdi_swap {
            sys_wgl_swap_buffers
        } else {
            std::mem::transmute(load(c"wglSwapBuffers")?)
        };
        Some((
            WglApi {
                module,
                make_current,
                delete_context,
                get_proc_address,
                swap_buffers,
            },
            create_ctx,
        ))
    }
}

fn find_mesa_opengl_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(explicit) = std::env::var("IROH_VIEW_OPENGL_DLL") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            out.push(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for name in ["mesa_opengl32.dll", "opengl32.dll"] {
            let p = dir.join(name);
            if p.is_file() {
                out.push(p);
            }
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let lower = dir.to_string_lossy().to_ascii_lowercase();
            if lower.contains("\\windows\\system32") || lower.contains("\\windows\\syswow64") {
                continue;
            }
            let p = dir.join("opengl32.dll");
            if p.is_file() && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

unsafe fn try_upgrade_wgl_context(
    api: &WglApi,
    hdc: HDC,
    legacy_ctx: HGLRC,
) -> HGLRC {
    unsafe {
        let mut hglrc = legacy_ctx;
        let p = api.load_proc(c"wglCreateContextAttribsARB");
        if !p.is_null() {
            let create_attribs: FnWglCreateContextAttribsArb = std::mem::transmute(p);
            let attribs = [
                WGL_CONTEXT_MAJOR_VERSION_ARB,
                3,
                WGL_CONTEXT_MINOR_VERSION_ARB,
                3,
                WGL_CONTEXT_PROFILE_MASK_ARB,
                WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB,
                0,
            ];
            let modern = create_attribs(hdc, HGLRC::default(), attribs.as_ptr());
            if !modern.is_invalid() && !modern.0.is_null() {
                if (api.make_current)(hdc, modern) != 0 {
                    let _ = (api.delete_context)(legacy_ctx);
                    hglrc = modern;
                } else {
                    let _ = (api.delete_context)(modern);
                }
            }
        }
        let swap_p = api.load_proc(c"wglSwapIntervalEXT");
        if !swap_p.is_null() {
            let swap_interval: FnWglSwapIntervalExt = std::mem::transmute(swap_p);
            let _ = swap_interval(0);
        }
        hglrc
    }
}

unsafe fn try_init_mesa_wgl(
    hdc: HDC,
    pfd: &PIXELFORMATDESCRIPTOR,
) -> Option<(WglApi, HGLRC, PathBuf)> {
    unsafe {
        // When falling back to Mesa because the system has no hardware OpenGL ICD (e.g. a VM
        // with QXL/Basic Display Adapter), Mesa's default `d3d12` driver can fail with
        // E_INVALIDARG (0x80070057) on Microsoft Basic Render Driver (WARP). Default to
        // `llvmpipe` unless the user explicitly chose a GALLIUM_DRIVER.
        if std::env::var_os("GALLIUM_DRIVER").is_none() {
            // SAFETY: invoked during single-threaded Win32Window startup before loading Mesa.
            std::env::set_var("GALLIUM_DRIVER", "llvmpipe");
        }
        for candidate in find_mesa_opengl_candidates() {
            let wide = to_wide_null(&candidate.to_string_lossy());
            let Ok(module) = LoadLibraryExW(
                PCWSTR(wide.as_ptr()),
                None,
                LOAD_WITH_ALTERED_SEARCH_PATH,
            ) else {
                continue;
            };
            let load = |sym: &CStr| GetProcAddress(module, PCSTR(sym.as_ptr().cast()));
            let (
                Some(choose_pf),
                Some(set_pf),
                Some(create_ctx),
                Some(make_cur),
                Some(del_ctx),
                Some(get_proc),
                Some(swap_buf),
            ) = (
                load(c"wglChoosePixelFormat"),
                load(c"wglSetPixelFormat"),
                load(c"wglCreateContext"),
                load(c"wglMakeCurrent"),
                load(c"wglDeleteContext"),
                load(c"wglGetProcAddress"),
                load(c"wglSwapBuffers"),
            )
            else {
                let _ = FreeLibrary(module);
                continue;
            };
            let choose_pf: FnWglChoosePixelFormat = std::mem::transmute(choose_pf);
            let set_pf: FnWglSetPixelFormat = std::mem::transmute(set_pf);
            let create_ctx: FnWglCreateContext = std::mem::transmute(create_ctx);
            let api = WglApi {
                module,
                make_current: std::mem::transmute(make_cur),
                delete_context: std::mem::transmute(del_ctx),
                get_proc_address: std::mem::transmute(get_proc),
                swap_buffers: std::mem::transmute(swap_buf),
            };
            let pf = choose_pf(hdc, pfd);
            if pf == 0 || set_pf(hdc, pf, pfd) == 0 {
                let _ = FreeLibrary(module);
                continue;
            }
            let legacy = create_ctx(hdc);
            if legacy.is_invalid() || legacy.0.is_null() {
                let _ = FreeLibrary(module);
                continue;
            }
            if (api.make_current)(hdc, legacy) == 0 {
                let _ = (api.delete_context)(legacy);
                let _ = FreeLibrary(module);
                continue;
            }
            let hglrc = try_upgrade_wgl_context(&api, hdc, legacy);
            if api.has_shaders() {
                return Some((api, hglrc, candidate));
            }
            let _ = (api.make_current)(HDC::default(), HGLRC::default());
            let _ = (api.delete_context)(hglrc);
            let _ = FreeLibrary(module);
        }
        None
    }
}

// Active grabbed HWND for WH_KEYBOARD_LL hook (only one viewer window is grabbed at a time).
static GRABBED_HWND: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static ACTIVE_LL_HOOK: RefCell<Option<HHOOK>> = const { RefCell::new(None) };
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let target_raw = GRABBED_HWND.load(Ordering::Acquire);
            if target_raw != 0 {
                let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
                let vk = kb.vkCode as u16;
                let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                let up = matches!(wparam.0 as u32, WM_KEYUP | WM_SYSKEYUP);
                // Intercept OS-reserved system keys/combos (Win keys, Alt+Tab, Alt+Esc, Ctrl+Esc)
                // and forward them straight to the viewer window so HotkeyState + remote get them.
                let alt_held = (kb.flags.0 & 0x20) != 0; // LLKHF_ALTDOWN
                let ctrl_held = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                let is_system_combo = matches!(vk, 0x5B | 0x5C) // VK_LWIN | VK_RWIN
                    || (alt_held && matches!(vk, 0x09 | 0x1B | 0x73)) // Alt+Tab, Alt+Esc, Alt+F4
                    || (ctrl_held && vk == 0x1B); // Ctrl+Esc
                if is_system_combo && (down || up) {
                    let hwnd = HWND(target_raw as *mut _);
                    let ext_bit = if (kb.flags.0 & 0x01) != 0 { 1isize << 24 } else { 0 };
                    let fake_lparam = LPARAM(((kb.scanCode as isize & 0xff) << 16) | ext_bit);
                    let msg = if down { WM_KEYDOWN } else { WM_KEYUP };
                    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                        Some(hwnd),
                        msg,
                        WPARAM(vk as usize),
                        fake_lparam,
                    );
                    return LRESULT(1);
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

/// Zero-polling Win32 auto-reset event handle used to wake the viewer UI thread from network,
/// decode, clipboard, and timer threads via `MsgWaitForMultipleObjects`.
pub struct WakeHandle(HANDLE);

unsafe impl Send for WakeHandle {}
unsafe impl Sync for WakeHandle {}

impl WakeHandle {
    pub fn new() -> Result<Self> {
        let h = unsafe { CreateEventW(None, false, false, None)? };
        Ok(Self(h))
    }

    pub fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    pub fn drain(&self) {
        // Auto-reset event is already cleared by MsgWaitForMultipleObjects.
    }

    pub fn wait(&self, timeout: Duration) {
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        unsafe {
            let handles = [self.0];
            let _ = MsgWaitForMultipleObjects(Some(&handles), false, ms, QS_ALLINPUT);
        }
    }
}

impl Drop for WakeHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct WindowState {
    width: u32,
    height: u32,
    dpi: u32,
    events: Vec<WindowEvent>,
    tracking_mouse: bool,
    pointer_hand: bool,
    overlay_cursor_override: bool,
    remote_cursor_enabled: bool,
    remote_hcursor: Option<HCURSOR>,
    cursor_hidden_locally: bool,
    wheel_v_accum: i32,
    wheel_h_accum: i32,
    grabbed: bool,
    focused: bool,
}

impl WindowState {
    fn modifier_state() -> u32 {
        unsafe {
            let mut m = 0u32;
            if (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0 {
                m |= MOD_SHIFT;
            }
            if (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0 {
                m |= MOD_CTRL;
            }
            if (GetKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0 {
                m |= MOD_ALT;
            }
            if ((GetKeyState(VK_LWIN.0 as i32) as u16 & 0x8000) != 0)
                || ((GetKeyState(VK_RWIN.0 as i32) as u16 & 0x8000) != 0)
            {
                m |= MOD_SUPER;
            }
            m
        }
    }

    fn apply_cursor(&mut self) {
        unsafe {
            let show_local = |visible: bool, hidden_flag: &mut bool| {
                if visible && *hidden_flag {
                    while ShowCursor(true) < 0 {}
                    *hidden_flag = false;
                } else if !visible && !*hidden_flag {
                    while ShowCursor(false) >= 0 {}
                    *hidden_flag = true;
                }
            };
            if self.overlay_cursor_override {
                show_local(true, &mut self.cursor_hidden_locally);
                let id = if self.pointer_hand { IDC_HAND } else { IDC_ARROW };
                if let Ok(cur) = LoadCursorW(None, id) {
                    SetCursor(Some(cur));
                }
                return;
            }
            if self.remote_cursor_enabled {
                if let Some(cur) = self.remote_hcursor {
                    show_local(true, &mut self.cursor_hidden_locally);
                    SetCursor(Some(cur));
                } else {
                    // Wait for software/native remote cursor: hide duplicate arrow.
                    show_local(false, &mut self.cursor_hidden_locally);
                }
                return;
            }
            show_local(true, &mut self.cursor_hidden_locally);
            let id = if self.pointer_hand { IDC_HAND } else { IDC_ARROW };
            if let Ok(cur) = LoadCursorW(None, id) {
                SetCursor(Some(cur));
            }
        }
    }
}

fn translate_unicode(vk: u16, scancode: u16) -> Option<char> {
    unsafe {
        let mut kb_state = [0u8; 256];
        if GetKeyboardState(&mut kb_state).is_err() {
            return None;
        }
        let mut out = [0u16; 8];
        let hkl = GetKeyboardLayout(0);
        // Flag 0x4 = do not alter dead-key state
        let n = ToUnicodeEx(u32::from(vk), u32::from(scancode), &kb_state, &mut out, 4, Some(hkl));
        if n == 1 {
            char::from_u32(u32::from(out[0]))
        } else {
            None
        }
    }
}

unsafe extern "system" fn viewer_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let st = &mut *ptr;

        match msg {
            WM_CLOSE => {
                st.events.push(WindowEvent::Close);
                return LRESULT(0);
            }
            WM_DESTROY => {
                return LRESULT(0);
            }
            WM_PAINT => {
                st.events.push(WindowEvent::Expose);
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            WM_SIZE => {
                let kind = wparam.0 as u32;
                if kind == SIZE_MINIMIZED {
                    st.events.push(WindowEvent::Visibility(false));
                } else {
                    let w = (lparam.0 & 0xffff) as u32;
                    let h = ((lparam.0 >> 16) & 0xffff) as u32;
                    if w > 0 && h > 0 {
                        st.width = w;
                        st.height = h;
                        st.events.push(WindowEvent::Visibility(true));
                        st.events.push(WindowEvent::Configure);
                    }
                    if st.grabbed && st.focused {
                        confine_cursor_to_client(hwnd);
                    }
                }
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                let new_dpi = (wparam.0 & 0xffff) as u32;
                if new_dpi >= 48 {
                    st.dpi = new_dpi;
                }
                let suggested = &*(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOOWNERZORDER,
                );
                st.events.push(WindowEvent::Configure);
                return LRESULT(0);
            }
            WM_SETFOCUS => {
                st.focused = true;
                if st.grabbed {
                    confine_cursor_to_client(hwnd);
                    GRABBED_HWND.store(hwnd.0 as isize, Ordering::Release);
                }
                st.events.push(WindowEvent::FocusIn);
                return LRESULT(0);
            }
            WM_KILLFOCUS => {
                st.focused = false;
                if st.grabbed {
                    let _ = ClipCursor(None);
                    GRABBED_HWND.store(0, Ordering::Release);
                }
                st.events.push(WindowEvent::FocusOut {
                    synthetic_grab: false,
                });
                return LRESULT(0);
            }
            WM_SETCURSOR => {
                if (lparam.0 & 0xffff) as u16 == HTCLIENT_LPARAM {
                    st.apply_cursor();
                    return LRESULT(1);
                }
            }
            WM_MOUSEMOVE => {
                if !st.tracking_mouse {
                    st.tracking_mouse = true;
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                    st.events.push(WindowEvent::Enter);
                }
                let x = (lparam.0 as i16) as i32;
                let y = ((lparam.0 >> 16) as i16) as i32;
                st.events.push(WindowEvent::Motion { x, y });
                return LRESULT(0);
            }
            WM_MOUSELEAVE => {
                st.tracking_mouse = false;
                st.events.push(WindowEvent::Leave);
                return LRESULT(0);
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_RBUTTONDOWN
            | WM_RBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let (button, down) = match msg {
                    WM_LBUTTONDOWN => (1, true),
                    WM_LBUTTONUP => (1, false),
                    WM_MBUTTONDOWN => (2, true),
                    WM_MBUTTONUP => (2, false),
                    WM_RBUTTONDOWN => (3, true),
                    WM_RBUTTONUP => (3, false),
                    WM_XBUTTONDOWN => {
                        let xb = ((wparam.0 >> 16) & 0xffff) as u16;
                        (if xb == 1 { 8 } else { 9 }, true)
                    }
                    WM_XBUTTONUP => {
                        let xb = ((wparam.0 >> 16) & 0xffff) as u16;
                        (if xb == 1 { 8 } else { 9 }, false)
                    }
                    _ => (0, false),
                };
                let x = (lparam.0 as i16) as i32;
                let y = ((lparam.0 >> 16) as i16) as i32;
                st.events.push(WindowEvent::Button {
                    button,
                    down,
                    x,
                    y,
                    state: WindowState::modifier_state(),
                });
                return LRESULT(0);
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let delta = ((wparam.0 >> 16) as i16) as i32;
                let mut pt = POINT {
                    x: (lparam.0 as i16) as i32,
                    y: ((lparam.0 >> 16) as i16) as i32,
                };
                let _ = ScreenToClient(hwnd, &mut pt);
                let state = WindowState::modifier_state();
                let accum = if msg == WM_MOUSEWHEEL {
                    st.wheel_v_accum += delta;
                    &mut st.wheel_v_accum
                } else {
                    st.wheel_h_accum += delta;
                    &mut st.wheel_h_accum
                };
                while accum.abs() >= WHEEL_DELTA {
                    let pos = *accum > 0;
                    *accum -= if pos { WHEEL_DELTA } else { -WHEEL_DELTA };
                    let button = match (msg == WM_MOUSEWHEEL, pos) {
                        (true, true) => 4,
                        (true, false) => 5,
                        (false, false) => 6,
                        (false, true) => 7,
                    };
                    st.events.push(WindowEvent::Button {
                        button,
                        down: true,
                        x: pt.x,
                        y: pt.y,
                        state,
                    });
                    st.events.push(WindowEvent::Button {
                        button,
                        down: false,
                        x: pt.x,
                        y: pt.y,
                        state,
                    });
                }
                return LRESULT(0);
            }
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
                let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
                let raw_vk = (wparam.0 & 0xffff) as u16;
                let scancode = ((lparam.0 >> 16) & 0xff) as u16;
                let extended = (lparam.0 & (1 << 24)) != 0;
                let vk = if raw_vk == VK_SHIFT.0 {
                    MapVirtualKeyW(u32::from(scancode), MAPVK_VSC_TO_VK_EX) as u16
                } else {
                    raw_vk
                };
                let state = WindowState::modifier_state();
                let shift = (state & MOD_SHIFT) != 0;
                let ctrl_or_alt = (state & (MOD_CTRL | MOD_ALT)) != 0;
                let caps = (GetKeyState(VK_CAPITAL.0 as i32) & 1) != 0;
                let unicode = if down && !ctrl_or_alt {
                    translate_unicode(vk, scancode)
                } else {
                    None
                };
                let keysym = vk_to_keysym(vk, scancode, extended, shift, caps, ctrl_or_alt, unicode);
                let keycode = u32::from(scancode) | if extended { 0x100 } else { 0 };
                let time = GetMessageTime() as u32;
                if keysym != 0 {
                    st.events.push(WindowEvent::Key {
                        keysym,
                        keycode,
                        state,
                        down,
                        time,
                    });
                }
                return LRESULT(0);
            }
            WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP | WM_POINTERCAPTURECHANGED => {
                let pid = (wparam.0 & 0xffff) as u32;
                let mut pinfo = POINTER_INFO::default();
                if GetPointerInfo(pid, &mut pinfo).is_ok() && pinfo.pointerType.0 == PT_TOUCH {
                    let mut tinfo = POINTER_TOUCH_INFO::default();
                    let have_touch = GetPointerTouchInfo(pid, &mut tinfo).is_ok();
                    let mut pt = pinfo.ptPixelLocation;
                    let _ = ScreenToClient(hwnd, &mut pt);
                    let phase = match msg {
                        WM_POINTERDOWN => TouchPhase::Down,
                        WM_POINTERUPDATE => TouchPhase::Motion,
                        WM_POINTERUP => TouchPhase::Up,
                        _ => TouchPhase::Cancel,
                    };
                    let (major, minor, orientation, pressure) = if have_touch {
                        let w = (tinfo.rcContact.right - tinfo.rcContact.left).max(0) as u32;
                        let h = (tinfo.rcContact.bottom - tinfo.rcContact.top).max(0) as u32;
                        (
                            (w > 0).then_some(w),
                            (h > 0).then_some(h),
                            Some(tinfo.orientation as i32),
                            Some(((tinfo.pressure * 1000) / 1024).min(1000) as u16),
                        )
                    } else {
                        (None, None, None, None)
                    };
                    st.events.push(WindowEvent::Touch {
                        id: pid as i32,
                        phase,
                        x: pt.x,
                        y: pt.y,
                        major,
                        minor,
                        orientation,
                        pressure,
                    });
                    st.events.push(WindowEvent::Touch {
                        id: 0,
                        phase: TouchPhase::Frame,
                        x: 0,
                        y: 0,
                        major: None,
                        minor: None,
                        orientation: None,
                        pressure: None,
                    });
                    return LRESULT(0);
                }
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

fn confine_cursor_to_client(hwnd: HWND) {
    unsafe {
        let mut rc = RECT::default();
        if GetClientRect(hwnd, &mut rc).is_ok() {
            let mut tl = POINT {
                x: rc.left,
                y: rc.top,
            };
            let mut br = POINT {
                x: rc.right,
                y: rc.bottom,
            };
            let _ = ClientToScreen(hwnd, &mut tl);
            let _ = ClientToScreen(hwnd, &mut br);
            let screen_rc = RECT {
                left: tl.x,
                top: tl.y,
                right: br.x,
                bottom: br.y,
            };
            let _ = ClipCursor(Some(&screen_rc));
        }
    }
}

fn create_hcursor_from_rgba(
    width: u16,
    height: u16,
    xhot: u16,
    yhot: u16,
    rgba: &[u8],
) -> Option<HCURSOR> {
    let w = usize::from(width);
    let h = usize::from(height);
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return None;
    }
    unsafe {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w as i32;
        bmi.bmiHeader.biHeight = -(h as i32); // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB.0;

        let mut bits: *mut c_void = ptr::null_mut();
        let hdc = GetDC(None);
        let hbm_color: HBITMAP = match CreateDIBSection(
            Some(hdc),
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        ) {
            Ok(b) if !bits.is_null() => b,
            _ => {
                ReleaseDC(None, hdc);
                return None;
            }
        };
        let dst = std::slice::from_raw_parts_mut(bits.cast::<u8>(), w * h * 4);
        for i in 0..(w * h) {
            let r = rgba[i * 4];
            let g = rgba[i * 4 + 1];
            let b = rgba[i * 4 + 2];
            let a = rgba[i * 4 + 3];
            // Un-premultiply slightly for Win32 ARGB cursor bitmap while keeping premultiplied safe.
            dst[i * 4] = b;
            dst[i * 4 + 1] = g;
            dst[i * 4 + 2] = r;
            dst[i * 4 + 3] = a;
        }
        let hbm_mask = CreateCompatibleBitmap(hdc, w as i32, h as i32);
        ReleaseDC(None, hdc);
        if hbm_mask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            return None;
        }
        let ii = ICONINFO {
            fIcon: false.into(),
            xHotspot: u32::from(xhot.min(width - 1)),
            yHotspot: u32::from(yhot.min(height - 1)),
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&ii).ok();
        let _ = DeleteObject(HGDIOBJ(hbm_color.0));
        let _ = DeleteObject(HGDIOBJ(hbm_mask.0));
        hicon.map(|ic| HCURSOR(ic.0))
    }
}

pub struct Win32Window {
    hwnd: HWND,
    hdc: HDC,
    hglrc: HGLRC,
    wgl: WglApi,
    pub gl: glow::Context,
    state: Box<WindowState>,
    fullscreen: bool,
    saved_placement: WINDOWPLACEMENT,
    saved_style: u32,
}

impl Win32Window {
    pub fn new(
        title: &str,
        class: &str,
        width: u32,
        height: u32,
        x: i32,
        y: i32,
    ) -> Result<Self> {
        enable_per_monitor_dpi_awareness();
        let w = width.max(64);
        let h = height.max(64);
        let class_wide = to_wide_null(if class.is_empty() { "IrohView" } else { class });
        let title_wide = to_wide_null(title);

        let hinstance = unsafe { GetModuleHandleW(None)? };
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_OWNDC,
            lpfnWndProc: Some(viewer_wndproc),
            hInstance: hinstance.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            lpszClassName: PCWSTR(class_wide.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                PCWSTR(class_wide.as_ptr()),
                PCWSTR(title_wide.as_ptr()),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                x.max(0),
                y.max(0),
                w as i32,
                h as i32,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .context("CreateWindowExW(Win32Window) failed")?
        };

        // Exclude this local viewer window from DXGI/WGC capture automatically to prevent hall-of-mirrors.
        unsafe {
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        }

        let hdc = unsafe { GetDC(Some(hwnd)) };
        if hdc.is_invalid() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            bail!("GetDC(hwnd) failed");
        }

        let pfd = PIXELFORMATDESCRIPTOR {
            nSize: std::mem::size_of::<PIXELFORMATDESCRIPTOR>() as u16,
            nVersion: 1,
            dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
            iPixelType: PFD_TYPE_RGBA,
            cColorBits: 32,
            cAlphaBits: 8,
            iLayerType: PFD_MAIN_PLANE.0 as u8,
            ..Default::default()
        };
        // Try the native system OpenGL ICD (System32\opengl32.dll) first so hardware GPUs
        // (NVIDIA / AMD / Intel) run at full native speed. If System32\opengl32.dll only
        // exposes Microsoft GDI Generic OpenGL 1.1 (no shaders, e.g. QXL/VirtIO VM or basic
        // display driver), unload it and fall back to Mesa's WGL opengl32.dll.
        let sys_wgl: Option<(WglApi, HGLRC)> = unsafe {
            let sys_name = to_wide_null("opengl32.dll");
            let mut result = None;
            if let Ok(sys_mod) =
                LoadLibraryExW(PCWSTR(sys_name.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            {
                let pf = ChoosePixelFormat(hdc, &pfd);
                if pf != 0
                    && SetPixelFormat(hdc, pf, &pfd).is_ok()
                    && let Some((api, create_ctx)) = load_wgl_api(sys_mod, true)
                {
                    let legacy = create_ctx(hdc);
                    if !legacy.is_invalid() && !legacy.0.is_null() {
                        if (api.make_current)(hdc, legacy) != 0 {
                            let upgraded = try_upgrade_wgl_context(&api, hdc, legacy);
                            if api.has_shaders() {
                                result = Some((api, upgraded));
                            } else {
                                let _ = (api.make_current)(HDC::default(), HGLRC::default());
                                let _ = (api.delete_context)(upgraded);
                            }
                        } else {
                            let _ = (api.delete_context)(legacy);
                        }
                    }
                }
                if result.is_none() {
                    let _ = FreeLibrary(sys_mod);
                }
            }
            result
        };

        let (wgl, hglrc) = match sys_wgl {
            Some(pair) => pair,
            None => match unsafe { try_init_mesa_wgl(hdc, &pfd) } {
                Some((mesa_api, mesa_ctx, path)) => {
                    eprintln!(
                        "Win32 WGL: system OpenGL lacks shaders (GDI Generic 1.1); using Mesa fallback {}",
                        path.display()
                    );
                    (mesa_api, mesa_ctx)
                }
                None => {
                    unsafe {
                        ReleaseDC(Some(hwnd), hdc);
                        let _ = DestroyWindow(hwnd);
                    }
                    bail!(
                        "Win32 OpenGL driver does not support shaders (Microsoft GDI Generic 1.1). \
                         Install a GPU OpenGL driver, or provide Mesa opengl32.dll via PATH or IROH_VIEW_OPENGL_DLL."
                    );
                }
            },
        };

        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                let Ok(cname) = CString::new(name) else {
                    return ptr::null();
                };
                wgl.load_proc(&cname)
            })
        };

        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let actual_w = (rc.right - rc.left).max(1) as u32;
        let actual_h = (rc.bottom - rc.top).max(1) as u32;
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);

        let mut state = Box::new(WindowState {
            width: actual_w,
            height: actual_h,
            dpi,
            events: Vec::new(),
            tracking_mouse: false,
            pointer_hand: false,
            overlay_cursor_override: false,
            remote_cursor_enabled: false,
            remote_hcursor: None,
            cursor_hidden_locally: false,
            wheel_v_accum: 0,
            wheel_h_accum: 0,
            grabbed: false,
            focused: true,
        });

        unsafe {
            let ptr = &mut *state as *mut WindowState as isize;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr);
            let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_SHOW);
        }

        let saved_style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
        let mut saved_placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        unsafe {
            let _ = GetWindowPlacement(hwnd, &mut saved_placement);
        }

        let _ = CStr::from_bytes_with_nul;
        ensure!(actual_w > 0 && actual_h > 0, "invalid Win32 viewer client rect");

        Ok(Self {
            hwnd,
            hdc,
            hglrc,
            wgl,
            gl,
            state,
            fullscreen: false,
            saved_placement,
            saved_style,
        })
    }

    pub fn width(&self) -> u32 {
        self.state.width
    }

    pub fn height(&self) -> u32 {
        self.state.height
    }

    pub fn dpi_scale(&self) -> f32 {
        (self.state.dpi as f32 / 96.0).clamp(0.5, 4.0)
    }

    pub fn make_current(&self) {
        unsafe {
            let _ = (self.wgl.make_current)(self.hdc, self.hglrc);
        }
    }

    pub fn swap(&self) {
        unsafe {
            let _ = (self.wgl.swap_buffers)(self.hdc);
        }
    }

    pub fn set_pointer_hand(&mut self, hand: bool) {
        if self.state.pointer_hand != hand {
            self.state.pointer_hand = hand;
            self.state.apply_cursor();
        }
    }

    pub fn set_overlay_cursor_override(&mut self, active: bool) {
        if self.state.overlay_cursor_override != active {
            self.state.overlay_cursor_override = active;
            self.state.apply_cursor();
        }
    }

    pub fn set_remote_cursor_enabled(&mut self, enabled: bool) {
        if self.state.remote_cursor_enabled != enabled {
            self.state.remote_cursor_enabled = enabled;
            self.state.apply_cursor();
        }
    }

    pub fn set_remote_cursor_rgba(
        &mut self,
        width: u16,
        height: u16,
        xhot: u16,
        yhot: u16,
        rgba: &[u8],
    ) -> bool {
        if let Some(old) = self.state.remote_hcursor.take() {
            unsafe {
                let _ = DestroyIcon(windows::Win32::UI::WindowsAndMessaging::HICON(old.0));
            }
        }
        if let Some(cur) = create_hcursor_from_rgba(width, height, xhot, yhot, rgba) {
            self.state.remote_hcursor = Some(cur);
            self.state.apply_cursor();
            true
        } else {
            false
        }
    }

    pub fn has_native_remote_cursor(&self) -> bool {
        self.state.remote_hcursor.is_some()
    }

    pub fn is_grabbed(&self) -> bool {
        self.state.grabbed
    }

    pub fn grab_input(&mut self) -> Result<()> {
        self.state.grabbed = true;
        if self.state.focused {
            confine_cursor_to_client(self.hwnd);
            GRABBED_HWND.store(self.hwnd.0 as isize, Ordering::Release);
        }
        ACTIVE_LL_HOOK.with(|slot| {
            let mut guard = slot.borrow_mut();
            if guard.is_none() {
                let hook = unsafe {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0).ok()
                };
                *guard = hook;
            }
        });
        Ok(())
    }

    pub fn ungrab_input(&mut self) {
        self.state.grabbed = false;
        GRABBED_HWND.store(0, Ordering::Release);
        unsafe {
            let _ = ClipCursor(None);
        }
        ACTIVE_LL_HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().take() {
                unsafe {
                    let _ = UnhookWindowsHookEx(hook);
                }
            }
        });
    }

    pub fn set_fullscreen(&mut self, fullscreen: bool) {
        if self.fullscreen == fullscreen {
            return;
        }
        self.fullscreen = fullscreen;
        unsafe {
            if fullscreen {
                self.saved_style = GetWindowLongW(self.hwnd, GWL_STYLE) as u32;
                self.saved_placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
                let _ = GetWindowPlacement(self.hwnd, &mut self.saved_placement);
                let hmon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                    let r = mi.rcMonitor;
                    SetWindowLongW(
                        self.hwnd,
                        GWL_STYLE,
                        (self.saved_style & !WS_OVERLAPPEDWINDOW.0) as i32,
                    );
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(HWND_TOP),
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                    );
                }
            } else {
                SetWindowLongW(self.hwnd, GWL_STYLE, self.saved_style as i32);
                let _ = SetWindowPlacement(self.hwnd, &self.saved_placement);
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOOWNERZORDER
                        | SWP_FRAMECHANGED
                        | windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                        | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE,
                );
            }
        }
    }

    pub fn set_title(&self, title: &str) {
        let wide = to_wide_null(title);
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(
                self.hwnd,
                PCWSTR(wide.as_ptr()),
            );
        }
    }

    pub fn events(&mut self) -> Vec<WindowEvent> {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
            unsafe {
                DispatchMessageW(&msg);
            }
        }
        std::mem::take(&mut self.state.events)
    }
}

impl Drop for Win32Window {
    fn drop(&mut self) {
        self.ungrab_input();
        if self.state.cursor_hidden_locally {
            unsafe {
                while ShowCursor(true) < 0 {}
            }
            self.state.cursor_hidden_locally = false;
        }
        if let Some(cur) = self.state.remote_hcursor.take() {
            unsafe {
                let _ = DestroyIcon(windows::Win32::UI::WindowsAndMessaging::HICON(cur.0));
            }
        }
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = (self.wgl.make_current)(HDC::default(), HGLRC::default());
            let _ = (self.wgl.delete_context)(self.hglrc);
            let _ = FreeLibrary(self.wgl.module);
            ReleaseDC(Some(self.hwnd), self.hdc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
