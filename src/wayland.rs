use crate::{
    capture_gpu::GpuFrame,
    cursor::{CursorPoll, CursorShapeData},
    protocol::{Input, MAX_SOURCES, Selection, Source, StreamStatus, TouchPhase},
    x11::CapturedFrame,
};
use anyhow::{Context, Result, bail, ensure};
use ffmpeg_next::{ffi, format::Pixel, frame::Video};
use std::{
    collections::{HashMap, HashSet},
    ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use zbus::{
    blocking::{Connection, Proxy},
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

// ============================================================================
// Minimal pure-Rust Wayland wire protocol client
// ============================================================================

const WL_DISPLAY_ID: u32 = 1;
const WL_DISPLAY_SYNC: u16 = 0;
const WL_DISPLAY_GET_REGISTRY: u16 = 1;
const WL_DISPLAY_EVENT_ERROR: u16 = 0;
const WL_DISPLAY_EVENT_DELETE_ID: u16 = 1;

const WL_REGISTRY_BIND: u16 = 0;
const WL_REGISTRY_EVENT_GLOBAL: u16 = 0;

const WL_CALLBACK_EVENT_DONE: u16 = 0;

const WL_OUTPUT_EVENT_GEOMETRY: u16 = 0;
const WL_OUTPUT_EVENT_MODE: u16 = 1;
const WL_OUTPUT_EVENT_SCALE: u16 = 3;
const WL_OUTPUT_EVENT_NAME: u16 = 4;
const WL_OUTPUT_MODE_CURRENT: u32 = 1;

const ZXDG_OUTPUT_MANAGER_GET_XDG_OUTPUT: u16 = 1;
const ZXDG_OUTPUT_EVENT_LOGICAL_POSITION: u16 = 0;
const ZXDG_OUTPUT_EVENT_LOGICAL_SIZE: u16 = 1;
const ZXDG_OUTPUT_EVENT_NAME: u16 = 3;

const KDE_OUTPUT_ORDER_EVENT_OUTPUT: u16 = 0;

const ZKDE_SCREENCAST_STREAM_OUTPUT: u16 = 0;
const ZKDE_SCREENCAST_STREAM_WINDOW: u16 = 1;
const ZKDE_SCREENCAST_STREAM_REGION: u16 = 4;
const ZKDE_SCREENCAST_POINTER_HIDDEN: u32 = 1;
const ZKDE_SCREENCAST_POINTER_EMBEDDED: u32 = 2;
const ZKDE_SCREENCAST_POINTER_METADATA: u32 = 4;

const ZKDE_SCREENCAST_STREAM_CLOSE: u16 = 0;
const ZKDE_SCREENCAST_STREAM_EVENT_CLOSED: u16 = 0;
const ZKDE_SCREENCAST_STREAM_EVENT_CREATED: u16 = 1;
const ZKDE_SCREENCAST_STREAM_EVENT_FAILED: u16 = 2;
const ZKDE_SCREENCAST_STREAM_EVENT_SERIAL: u16 = 3;

const PLASMA_WM_GET_WINDOW_BY_UUID: u16 = 2;
const PLASMA_WM_EVENT_WINDOW_WITH_UUID: u16 = 4;
const PLASMA_WIN_SET_STATE: u16 = 0;
const PLASMA_WIN_DESTROY: u16 = 7;
const PLASMA_WIN_EVENT_TITLE_CHANGED: u16 = 0;
const PLASMA_WIN_EVENT_APP_ID_CHANGED: u16 = 1;
const PLASMA_WIN_EVENT_STATE_CHANGED: u16 = 2;
const PLASMA_WIN_EVENT_UNMAPPED: u16 = 5;
const PLASMA_WIN_EVENT_PARENT_WINDOW: u16 = 7;
const PLASMA_WIN_EVENT_GEOMETRY: u16 = 8;
const PLASMA_WIN_EVENT_CLIENT_GEOMETRY: u16 = 17;

const PLASMA_WIN_STATE_ACTIVE: u32 = 0x1;
const PLASMA_WIN_STATE_MINIMIZED: u32 = 0x2;
const PLASMA_WIN_STATE_MAXIMIZED: u32 = 0x4;
const PLASMA_WIN_STATE_SKIPTASKBAR: u32 = 0x1000;
const PLASMA_WIN_STATE_SKIPSWITCHER: u32 = 0x40000;
const PLASMA_WIN_STATE_EXCLUDE_FROM_CAPTURE: u32 = 0x200000;

const FAKE_INPUT_AUTHENTICATE: u16 = 0;
const FAKE_INPUT_BUTTON: u16 = 2;
const FAKE_INPUT_AXIS: u16 = 3;
const FAKE_INPUT_TOUCH_DOWN: u16 = 4;
const FAKE_INPUT_TOUCH_MOTION: u16 = 5;
const FAKE_INPUT_TOUCH_UP: u16 = 6;
const FAKE_INPUT_TOUCH_CANCEL: u16 = 7;
const FAKE_INPUT_TOUCH_FRAME: u16 = 8;
const FAKE_INPUT_POINTER_MOTION_ABSOLUTE: u16 = 9;
const FAKE_INPUT_KEYBOARD_KEY: u16 = 10;
const FAKE_INPUT_DESTROY: u16 = 11;
const FAKE_INPUT_KEYBOARD_KEYSYM: u16 = 12;

// wl_shm / wl_shm_pool / wl_buffer
const WL_SHM_CREATE_POOL: u16 = 0;
const WL_SHM_POOL_CREATE_BUFFER: u16 = 0;
const WL_SHM_POOL_DESTROY: u16 = 1;
const WL_BUFFER_DESTROY: u16 = 0;
const WL_SHM_FORMAT_ARGB8888: u32 = 0;
const WL_SHM_FORMAT_XRGB8888: u32 = 1;
const WL_SHM_FORMAT_ABGR8888: u32 = 0x3432_4241;
const WL_SHM_FORMAT_XBGR8888: u32 = 0x3432_4258;

// zwlr_foreign_toplevel_manager_v1 (Sway, Hyprland, River, LabWC, Wayfire, Niri, COSMIC)
const WLR_TOPLEVEL_MGR_STOP: u16 = 0;
const WLR_TOPLEVEL_MGR_EVENT_TOPLEVEL: u16 = 0;
const WLR_TOPLEVEL_SET_MAXIMIZED: u16 = 0;
const WLR_TOPLEVEL_UNSET_MINIMIZED: u16 = 3;
const WLR_TOPLEVEL_ACTIVATE: u16 = 4;
const WLR_TOPLEVEL_DESTROY: u16 = 7;
const WLR_TOPLEVEL_EVENT_TITLE: u16 = 0;
const WLR_TOPLEVEL_EVENT_APP_ID: u16 = 1;
const WLR_TOPLEVEL_EVENT_OUTPUT_ENTER: u16 = 2;
const WLR_TOPLEVEL_EVENT_OUTPUT_LEAVE: u16 = 3;
const WLR_TOPLEVEL_EVENT_STATE: u16 = 4;
const WLR_TOPLEVEL_EVENT_CLOSED: u16 = 6;
const WLR_TOPLEVEL_EVENT_PARENT: u16 = 7;
const WLR_TOPLEVEL_STATE_MAXIMIZED: u32 = 0;
const WLR_TOPLEVEL_STATE_MINIMIZED: u32 = 1;
const WLR_TOPLEVEL_STATE_ACTIVATED: u32 = 2;

// ext_foreign_toplevel_list_v1 (upstream protocol: Niri, COSMIC, wlroots 0.18+, Hyprland)
const EXT_TOPLEVEL_LIST_STOP: u16 = 0;
const EXT_TOPLEVEL_LIST_DESTROY: u16 = 1;
const EXT_TOPLEVEL_LIST_EVENT_TOPLEVEL: u16 = 0;
const EXT_TOPLEVEL_HANDLE_DESTROY: u16 = 0;
const EXT_TOPLEVEL_HANDLE_EVENT_CLOSED: u16 = 0;
const EXT_TOPLEVEL_HANDLE_EVENT_TITLE: u16 = 2;
const EXT_TOPLEVEL_HANDLE_EVENT_APP_ID: u16 = 3;
const EXT_TOPLEVEL_HANDLE_EVENT_IDENTIFIER: u16 = 4;

// zwlr_screencopy_manager_v1 (zero-prompt headless capture on wlroots/Sway/Hyprland/LabWC/Wayfire/River)
const WLR_SCREENCOPY_MGR_CAPTURE_OUTPUT: u16 = 0;
const WLR_SCREENCOPY_MGR_DESTROY: u16 = 2;
const WLR_SCREENCOPY_FRAME_COPY: u16 = 0;
const WLR_SCREENCOPY_FRAME_DESTROY: u16 = 1;
const WLR_SCREENCOPY_FRAME_COPY_WITH_DAMAGE: u16 = 2;
const WLR_SCREENCOPY_EVENT_BUFFER: u16 = 0;
const WLR_SCREENCOPY_EVENT_FLAGS: u16 = 1;
const WLR_SCREENCOPY_EVENT_READY: u16 = 2;
const WLR_SCREENCOPY_EVENT_FAILED: u16 = 3;
const WLR_SCREENCOPY_EVENT_BUFFER_DONE: u16 = 6;
const WLR_SCREENCOPY_FLAG_Y_INVERT: u32 = 1;

// zwlr_virtual_pointer_manager_v1 (zero-permission pointer input on wlroots/Sway/Hyprland/Niri/COSMIC)
const WLR_VPTR_MGR_CREATE: u16 = 0;
const WLR_VPTR_MOTION_ABS: u16 = 1;
const WLR_VPTR_BUTTON: u16 = 2;
const WLR_VPTR_AXIS: u16 = 3;
const WLR_VPTR_FRAME: u16 = 4;
const WLR_VPTR_AXIS_SOURCE: u16 = 5;
const WLR_VPTR_DESTROY: u16 = 8;

// zwp_virtual_keyboard_manager_v1 (zero-permission keyboard input on wlroots/Sway/Hyprland/Niri/COSMIC)
const ZWP_VKBD_MGR_CREATE: u16 = 0;
const ZWP_VKBD_KEYMAP: u16 = 0;
const ZWP_VKBD_KEY: u16 = 1;
const ZWP_VKBD_MODIFIERS: u16 = 2;
const ZWP_VKBD_DESTROY: u16 = 3;

struct WlBuf {
    bytes: Vec<u8>,
}

impl WlBuf {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(64),
        }
    }

    fn u32(&mut self, v: u32) {
        self.bytes.extend_from_slice(&v.to_ne_bytes());
    }

    fn i32(&mut self, v: i32) {
        self.bytes.extend_from_slice(&v.to_ne_bytes());
    }

    fn fixed(&mut self, v: f64) {
        let raw = (v * 256.0).round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
        self.i32(raw);
    }

    fn string(&mut self, s: &str) {
        let raw = s.as_bytes();
        let len = (raw.len() + 1) as u32;
        self.u32(len);
        self.bytes.extend_from_slice(raw);
        self.bytes.push(0);
        while !self.bytes.len().is_multiple_of(4) {
            self.bytes.push(0);
        }
    }
}

struct WlReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> WlReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn u32(&mut self) -> Option<u32> {
        let slice = self.data.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        Some(u32::from_ne_bytes(slice.try_into().ok()?))
    }

    fn i32(&mut self) -> Option<i32> {
        Some(self.u32()? as i32)
    }

    fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        if len == 0 {
            return Some(String::new());
        }
        let padded = (len + 3) & !3;
        let bytes = self.data.get(self.pos..self.pos + padded)?;
        self.pos += padded;
        let str_bytes = &bytes[..len.saturating_sub(1)];
        Some(String::from_utf8_lossy(str_bytes).into_owned())
    }

    fn array_u32(&mut self) -> Option<Vec<u32>> {
        let len = self.u32()? as usize;
        let padded = (len + 3) & !3;
        let bytes = self.data.get(self.pos..self.pos + padded)?;
        self.pos += padded;
        let mut out = Vec::with_capacity(len / 4);
        for chunk in bytes[..len].chunks_exact(4) {
            out.push(u32::from_ne_bytes(chunk.try_into().ok()?));
        }
        Some(out)
    }
}

fn create_memfd(name: &CStr, size: usize) -> Result<OwnedFd> {
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    ensure!(fd >= 0, "memfd_create failed: {}", std::io::Error::last_os_error());
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    ensure!(
        unsafe { libc::ftruncate(owned.as_raw_fd(), size as libc::off_t) } == 0,
        "ftruncate memfd({size}) failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(owned)
}

#[derive(Clone, Debug)]
struct WlGlobal {
    name: u32,
    interface: String,
    version: u32,
}

pub fn wayland_socket_path() -> Result<PathBuf> {
    let display = std::env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|v| !v.is_empty())
        .context("WAYLAND_DISPLAY is not set")?;
    let path = PathBuf::from(&display);
    if path.is_absolute() {
        return Ok(path);
    }
    let uid = unsafe { libc::geteuid() };
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
    Ok(runtime.join(path))
}

struct WlConn {
    stream: UnixStream,
    next_id: u32,
    registry_id: u32,
    globals: Vec<WlGlobal>,
}

impl WlConn {
    fn connect() -> Result<Self> {
        let path = wayland_socket_path()?;
        let stream = UnixStream::connect(&path)
            .with_context(|| format!("failed to connect to Wayland socket {}", path.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut conn = Self {
            stream,
            next_id: 2,
            registry_id: 0,
            globals: Vec::new(),
        };
        let reg_id = conn.alloc_id();
        conn.registry_id = reg_id;
        let mut payload = WlBuf::new();
        payload.u32(reg_id);
        conn.send(WL_DISPLAY_ID, WL_DISPLAY_GET_REGISTRY, &payload.bytes)?;
        let mut globals = Vec::new();
        conn.roundtrip(|obj, op, body| {
            if obj == reg_id && op == WL_REGISTRY_EVENT_GLOBAL {
                let mut r = WlReader::new(body);
                if let (Some(name), Some(interface), Some(version)) =
                    (r.u32(), r.string(), r.u32())
                {
                    globals.push(WlGlobal {
                        name,
                        interface,
                        version,
                    });
                }
            }
        })?;
        conn.globals = globals;
        Ok(conn)
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn send(&mut self, obj_id: u32, opcode: u16, payload: &[u8]) -> Result<()> {
        let total = 8 + payload.len();
        ensure!(total <= u16::MAX as usize && total.is_multiple_of(4), "invalid Wayland message size");
        let mut frame = Vec::with_capacity(total);
        frame.extend_from_slice(&obj_id.to_ne_bytes());
        let word1 = ((total as u32) << 16) | u32::from(opcode);
        frame.extend_from_slice(&word1.to_ne_bytes());
        frame.extend_from_slice(payload);
        self.stream.write_all(&frame)?;
        Ok(())
    }

    fn send_with_fd(&mut self, obj_id: u32, opcode: u16, payload: &[u8], fd: RawFd) -> Result<()> {
        let total = 8 + payload.len();
        ensure!(total <= u16::MAX as usize && total.is_multiple_of(4), "invalid Wayland message size");
        let mut frame = Vec::with_capacity(total);
        frame.extend_from_slice(&obj_id.to_ne_bytes());
        let word1 = ((total as u32) << 16) | u32::from(opcode);
        frame.extend_from_slice(&word1.to_ne_bytes());
        frame.extend_from_slice(payload);

        let mut iov = libc::iovec {
            iov_base: frame.as_mut_ptr().cast(),
            iov_len: frame.len(),
        };
        let mut cmsg_buf = [0u8; 64];
        let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
        ensure!(cmsg_space <= cmsg_buf.len(), "cmsg buffer too small");
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space;

        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            ensure!(!cmsg.is_null(), "CMSG_FIRSTHDR returned null");
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize;
            ptr::copy_nonoverlapping(
                (&fd as *const RawFd).cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                std::mem::size_of::<RawFd>(),
            );
            let sent = libc::sendmsg(self.stream.as_raw_fd(), &msg, libc::MSG_NOSIGNAL);
            ensure!(
                sent == frame.len() as isize,
                "Wayland sendmsg with fd failed: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    }

    fn wait_readable(&self, timeout_ms: i32) -> Result<bool> {
        let mut pfd = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(err.into());
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 && rc > 0 {
            return Ok(true);
        }
        Ok(rc > 0)
    }

    fn read_event(&mut self) -> Result<(u32, u16, Vec<u8>)> {
        let mut hdr = [0u8; 8];
        self.stream.read_exact(&mut hdr)?;
        let obj = u32::from_ne_bytes(hdr[0..4].try_into().unwrap());
        let word1 = u32::from_ne_bytes(hdr[4..8].try_into().unwrap());
        let size = (word1 >> 16) as usize;
        let op = (word1 & 0xffff) as u16;
        ensure!(size >= 8 && size.is_multiple_of(4), "corrupt Wayland event header (size={size})");
        let mut body = vec![0u8; size - 8];
        if !body.is_empty() {
            self.stream.read_exact(&mut body)?;
        }
        Ok((obj, op, body))
    }

    fn try_read_event(&mut self) -> Result<Option<(u32, u16, Vec<u8>)>> {
        self.stream.set_nonblocking(true)?;
        let mut hdr = [0u8; 8];
        let res = match self.stream.read(&mut hdr) {
            Ok(0) => {
                let _ = self.stream.set_nonblocking(false);
                bail!("Wayland compositor closed connection");
            }
            Ok(n) => {
                let _ = self.stream.set_nonblocking(false);
                if n < 8 {
                    self.stream.read_exact(&mut hdr[n..])?;
                }
                let obj = u32::from_ne_bytes(hdr[0..4].try_into().unwrap());
                let word1 = u32::from_ne_bytes(hdr[4..8].try_into().unwrap());
                let size = (word1 >> 16) as usize;
                let op = (word1 & 0xffff) as u16;
                ensure!(size >= 8 && size.is_multiple_of(4), "corrupt Wayland event header");
                let mut body = vec![0u8; size - 8];
                if !body.is_empty() {
                    self.stream.read_exact(&mut body)?;
                }
                Ok(Some((obj, op, body)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let _ = self.stream.set_nonblocking(false);
                Ok(None)
            }
            Err(e) => {
                let _ = self.stream.set_nonblocking(false);
                Err(e.into())
            }
        };
        res
    }

    fn roundtrip(&mut self, mut on_event: impl FnMut(u32, u16, &[u8])) -> Result<()> {
        let cb_id = self.alloc_id();
        let mut payload = WlBuf::new();
        payload.u32(cb_id);
        self.send(WL_DISPLAY_ID, WL_DISPLAY_SYNC, &payload.bytes)?;
        loop {
            let (obj, op, body) = self.read_event()?;
            if obj == WL_DISPLAY_ID && op == WL_DISPLAY_EVENT_ERROR {
                let mut r = WlReader::new(&body);
                let err_obj = r.u32().unwrap_or(0);
                let code = r.u32().unwrap_or(0);
                let msg = r.string().unwrap_or_default();
                bail!("Wayland protocol error on object {err_obj} (code {code}): {msg}");
            }
            if obj == WL_DISPLAY_ID && op == WL_DISPLAY_EVENT_DELETE_ID {
                continue;
            }
            if obj == cb_id && op == WL_CALLBACK_EVENT_DONE {
                return Ok(());
            }
            on_event(obj, op, &body);
        }
    }

    fn bind(&mut self, name: u32, interface: &str, version: u32) -> Result<u32> {
        let id = self.alloc_id();
        let mut p = WlBuf::new();
        p.u32(name);
        p.string(interface);
        p.u32(version);
        p.u32(id);
        self.send(self.registry_id, WL_REGISTRY_BIND, &p.bytes)?;
        Ok(id)
    }

    fn find_global(&self, interface: &str) -> Option<&WlGlobal> {
        self.globals.iter().find(|g| g.interface == interface)
    }

    fn is_kwin(&self) -> bool {
        self.globals.iter().any(|g| {
            matches!(
                g.interface.as_str(),
                "kde_output_order_v1"
                    | "kde_output_management_v2"
                    | "org_kde_plasma_shell"
                    | "org_kde_kwin_idle"
            )
        })
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn screen_id_from_name(name: &str) -> u64 {
    (1u64 << 63) | (fnv1a_64(name.as_bytes()) & 0x7fff_ffff_ffff_ffff).max(1)
}

fn window_id_from_uuid(uuid: &str) -> u64 {
    let h = fnv1a_64(uuid.as_bytes()) & 0x7fff_ffff_ffff_ffff;
    if h < 2 { h + 2 } else { h }
}

const KWIN_REQUIRED_INTERFACES: &str =
    "zkde_screencast_unstable_v1,org_kde_plasma_window_management,org_kde_kwin_fake_input";

fn user_applications_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("applications"));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".local/share/applications"))
}

fn desktop_file_grants_kwin(path: &Path, exe_str: &str) -> bool {
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    let mut exec_match = false;
    let mut has_screencast = false;
    for line in content.lines() {
        let line = line.trim();
        if let Some(exec) = line.strip_prefix("Exec=") {
            let trimmed = exec.trim().trim_matches('"');
            if trimmed == exe_str {
                exec_match = true;
            }
        } else if let Some(ifaces) = line.strip_prefix("X-KDE-Wayland-Interfaces=")
            && ifaces
                .split(',')
                .any(|item| item.trim() == "zkde_screencast_unstable_v1")
        {
            has_screencast = true;
        }
    }
    exec_match && has_screencast
}

fn ensure_kwin_permission_desktop_file() -> Option<PathBuf> {
    if std::env::var("IROH_VIEW_NO_KWIN_DESKTOP").as_deref() == Ok("1") {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let exe_str = exe.to_str()?;
    let apps_dir = user_applications_dir()?;

    // Check existing system and user desktop files first.
    let mut search_dirs = vec![apps_dir.clone(), PathBuf::from("/usr/share/applications")];
    if let Some(data_dirs) = std::env::var_os("XDG_DATA_DIRS") {
        for entry in std::env::split_paths(&data_dirs) {
            let candidate = entry.join("applications");
            if !search_dirs.contains(&candidate) {
                search_dirs.push(candidate);
            }
        }
    }
    for dir in &search_dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "desktop")
                && desktop_file_grants_kwin(&path, exe_str)
            {
                return None;
            }
        }
    }

    if std::fs::create_dir_all(&apps_dir).is_err() {
        return None;
    }
    let filename = if exe_str == "/usr/bin/iroh-view" {
        "iroh-view-kwin.desktop".to_string()
    } else {
        format!("iroh-view-kwin-{:08x}.desktop", fnv1a_64(exe_str.as_bytes()) as u32)
    };
    let target = apps_dir.join(filename);
    let exec_line = if exe_str.contains(' ') {
        format!("\"{exe_str}\"")
    } else {
        exe_str.to_string()
    };
    let contents = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=iroh-view KWin Wayland permission\n\
         Comment=Allows iroh-view to capture screens/windows and inject input on KWin Wayland\n\
         Exec={exec_line}\n\
         X-KDE-Wayland-Interfaces={KWIN_REQUIRED_INTERFACES}\n\
         NoDisplay=true\n"
    );
    let tmp = apps_dir.join(format!(".iroh-view-kwin-{}.tmp", std::process::id()));
    if std::fs::write(&tmp, contents).is_ok() && std::fs::rename(&tmp, &target).is_ok() {
        Some(target)
    } else {
        let _ = std::fs::remove_file(&tmp);
        None
    }
}

/// Connect to Wayland, automatically installing a KWin permission `.desktop` file when running on
/// KWin without `zkde_screencast_unstable_v1` yet authorized.
fn connect_wayland_with_kwin_permissions() -> Result<WlConn> {
    let conn = WlConn::connect()?;
    if !conn.is_kwin() || conn.find_global("zkde_screencast_unstable_v1").is_some() {
        return Ok(conn);
    }
    if let Some(created) = ensure_kwin_permission_desktop_file() {
        eprintln!(
            "Installed KWin Wayland screencast permission file: {}",
            created.display()
        );
        drop(conn);
        // KWin 6 scans desktop files on new client connections; reconnect immediately first.
        let retry = WlConn::connect()?;
        if retry.find_global("zkde_screencast_unstable_v1").is_some() {
            return Ok(retry);
        }
        drop(retry);
        // Refresh KSycoca cache once if kbuildsycoca6 is available, then reconnect.
        let _ = Command::new("kbuildsycoca6")
            .arg("--noincremental")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        return WlConn::connect();
    }
    Ok(conn)
}

// ============================================================================
// Wayland output & window enumeration
// ============================================================================

/// Convert a Wayland `wl_output::mode` refresh rate in millihertz (e.g. `59950`, `144000`) to
/// integer Hz clamped to `1..=240`.
pub(crate) fn wayland_refresh_mhz_to_hz(mhz: i32) -> Option<u32> {
    if !(1000..=480_000).contains(&mhz) {
        return None;
    }
    Some(((f64::from(mhz) / 1000.0).round() as u32).clamp(1, crate::protocol::MAX_FPS))
}

#[derive(Clone, Debug)]
struct WaylandOutput {
    global_name: u32,
    name: String,
    logical_x: i32,
    logical_y: i32,
    logical_width: u32,
    logical_height: u32,
    physical_width: u32,
    physical_height: u32,
    primary: bool,
    refresh_hz: Option<u32>,
}

impl WaylandOutput {
    fn scale_x(&self) -> f64 {
        if self.logical_width > 0 {
            f64::from(self.physical_width) / f64::from(self.logical_width)
        } else {
            1.0
        }
    }

    fn scale_y(&self) -> f64 {
        if self.logical_height > 0 {
            f64::from(self.physical_height) / f64::from(self.logical_height)
        } else {
            1.0
        }
    }
}

#[derive(Clone, Debug)]
struct WaylandWindow {
    uuid: String,
    id: u64,
    title: String,
    app: String,
    logical_x: i32,
    logical_y: i32,
    logical_width: u32,
    logical_height: u32,
    physical_width: u32,
    physical_height: u32,
    state: u32,
    unmapped: bool,
    parent_uuid: Option<String>,
}

impl WaylandWindow {
    fn is_minimized(&self) -> bool {
        (self.state & PLASMA_WIN_STATE_MINIMIZED) != 0
    }

    fn is_excluded(&self) -> bool {
        self.unmapped
            || (self.state
                & (PLASMA_WIN_STATE_SKIPTASKBAR
                    | PLASMA_WIN_STATE_SKIPSWITCHER
                    | PLASMA_WIN_STATE_EXCLUDE_FROM_CAPTURE))
                != 0
            || self.app.eq_ignore_ascii_case("IrohView")
            || self.app.eq_ignore_ascii_case("iroh-view")
            || crate::protocol::match_screen_locker(&self.app, &self.title, None).is_some()
    }
}

#[derive(Clone, Debug)]
struct WaylandSnapshot {
    outputs: Vec<WaylandOutput>,
    windows: Vec<WaylandWindow>,
    has_kwin_screencast: bool,
    has_wlr_screencopy: bool,
    workspace_logical: (i32, i32, u32, u32),
    layout_physical: (u32, u32),
}

fn query_wayland_snapshot(conn: &mut WlConn) -> Result<WaylandSnapshot> {
    let has_kwin_screencast = conn.find_global("zkde_screencast_unstable_v1").is_some();
    let has_wlr_screencopy = conn.find_global("zwlr_screencopy_manager_v1").is_some()
        && conn.find_global("wl_shm").is_some();

    let xdg_mgr_id = if let Some(g) = conn.find_global("zxdg_output_manager_v1").cloned() {
        Some(conn.bind(g.name, &g.interface, g.version.min(3))?)
    } else {
        None
    };

    let order_id = if let Some(g) = conn.find_global("kde_output_order_v1").cloned() {
        Some(conn.bind(g.name, &g.interface, g.version.min(1))?)
    } else {
        None
    };

    let wm_id = if let Some(g) = conn.find_global("org_kde_plasma_window_management").cloned()
        && g.version >= 17
    {
        Some(conn.bind(g.name, &g.interface, g.version.min(21))?)
    } else {
        None
    };

    let wlr_tl_mgr_id = if wm_id.is_none()
        && let Some(g) = conn.find_global("zwlr_foreign_toplevel_manager_v1").cloned()
    {
        Some(conn.bind(g.name, &g.interface, g.version.min(3))?)
    } else {
        None
    };

    let ext_tl_list_id = if wm_id.is_none()
        && wlr_tl_mgr_id.is_none()
        && let Some(g) = conn.find_global("ext_foreign_toplevel_list_v1").cloned()
    {
        Some(conn.bind(g.name, &g.interface, g.version.min(1))?)
    } else {
        None
    };

    #[derive(Default)]
    struct RawOutput {
        global_name: u32,
        geom_x: i32,
        geom_y: i32,
        transform: i32,
        mode_w: u32,
        mode_h: u32,
        refresh_hz: Option<u32>,
        scale: i32,
        wl_name: Option<String>,
        xdg_name: Option<String>,
        logical_pos: Option<(i32, i32)>,
        logical_size: Option<(u32, u32)>,
    }

    let output_globals: Vec<WlGlobal> = conn
        .globals
        .iter()
        .filter(|g| g.interface == "wl_output")
        .cloned()
        .collect();

    let mut raw_outputs: HashMap<u32, RawOutput> = HashMap::new();
    let mut xdg_to_wl: HashMap<u32, u32> = HashMap::new();
    let mut output_ids: Vec<u32> = Vec::new();
    for g in output_globals {
        let oid = conn.bind(g.name, &g.interface, g.version.min(4))?;
        output_ids.push(oid);
        raw_outputs.insert(
            oid,
            RawOutput {
                global_name: g.name,
                scale: 1,
                ..Default::default()
            },
        );
        if let Some(mgr) = xdg_mgr_id {
            let xid = conn.alloc_id();
            let mut p = WlBuf::new();
            p.u32(xid);
            p.u32(oid);
            conn.send(mgr, ZXDG_OUTPUT_MANAGER_GET_XDG_OUTPUT, &p.bytes)?;
            xdg_to_wl.insert(xid, oid);
        }
    }

    #[derive(Default)]
    struct RawWlrWin {
        title: String,
        app_id: String,
        identifier: Option<String>,
        output_id: Option<u32>,
        state: u32,
        closed: bool,
        parent_obj: Option<u32>,
    }

    let mut output_order: Vec<String> = Vec::new();
    let mut window_uuids: Vec<String> = Vec::new();
    let mut wlr_wins: HashMap<u32, RawWlrWin> = HashMap::new();
    let mut wlr_win_order: Vec<u32> = Vec::new();
    let mut ext_wins: HashMap<u32, RawWlrWin> = HashMap::new();
    let mut ext_win_order: Vec<u32> = Vec::new();
    let mut oid_to_name: HashMap<u32, String> = HashMap::new();
    conn.roundtrip(|obj, op, body| {
        if let Some(raw) = raw_outputs.get_mut(&obj) {
            let mut r = WlReader::new(body);
            match op {
                WL_OUTPUT_EVENT_GEOMETRY => {
                    if let (
                        Some(x),
                        Some(y),
                        Some(_pw),
                        Some(_ph),
                        Some(_sub),
                        Some(_make),
                        Some(_model),
                        Some(transform),
                    ) = (
                        r.i32(),
                        r.i32(),
                        r.i32(),
                        r.i32(),
                        r.i32(),
                        r.string(),
                        r.string(),
                        r.i32(),
                    ) {
                        raw.geom_x = x;
                        raw.geom_y = y;
                        raw.transform = transform;
                    }
                }
                WL_OUTPUT_EVENT_MODE => {
                    if let (Some(flags), Some(w), Some(h), refresh_mhz) =
                        (r.u32(), r.i32(), r.i32(), r.i32())
                        && (flags & WL_OUTPUT_MODE_CURRENT) != 0
                        && w > 0
                        && h > 0
                    {
                        raw.mode_w = w as u32;
                        raw.mode_h = h as u32;
                        raw.refresh_hz = refresh_mhz.and_then(wayland_refresh_mhz_to_hz);
                    }
                }
                WL_OUTPUT_EVENT_SCALE => {
                    if let Some(s) = r.i32()
                        && s > 0
                    {
                        raw.scale = s;
                    }
                }
                WL_OUTPUT_EVENT_NAME => {
                    if let Some(name) = r.string()
                        && !name.is_empty()
                    {
                        raw.wl_name = Some(name);
                    }
                }
                _ => (),
            }
        } else if let Some(&wl_id) = xdg_to_wl.get(&obj)
            && let Some(raw) = raw_outputs.get_mut(&wl_id)
        {
            let mut r = WlReader::new(body);
            match op {
                ZXDG_OUTPUT_EVENT_LOGICAL_POSITION => {
                    if let (Some(x), Some(y)) = (r.i32(), r.i32()) {
                        raw.logical_pos = Some((x, y));
                    }
                }
                ZXDG_OUTPUT_EVENT_LOGICAL_SIZE => {
                    if let (Some(w), Some(h)) = (r.i32(), r.i32())
                        && w > 0
                        && h > 0
                    {
                        raw.logical_size = Some((w as u32, h as u32));
                    }
                }
                ZXDG_OUTPUT_EVENT_NAME => {
                    if let Some(name) = r.string()
                        && !name.is_empty()
                    {
                        raw.xdg_name = Some(name);
                    }
                }
                _ => (),
            }
        } else if Some(obj) == order_id && op == KDE_OUTPUT_ORDER_EVENT_OUTPUT {
            let mut r = WlReader::new(body);
            if let Some(name) = r.string()
                && !name.is_empty()
            {
                output_order.push(name);
            }
        } else if Some(obj) == wm_id && op == PLASMA_WM_EVENT_WINDOW_WITH_UUID {
            let mut r = WlReader::new(body);
            if let (Some(_internal_id), Some(uuid)) = (r.u32(), r.string())
                && !uuid.is_empty()
                && !window_uuids.contains(&uuid)
            {
                window_uuids.push(uuid);
            }
        } else if Some(obj) == wlr_tl_mgr_id && op == WLR_TOPLEVEL_MGR_EVENT_TOPLEVEL {
            let mut r = WlReader::new(body);
            if let Some(handle_id) = r.u32() {
                wlr_win_order.push(handle_id);
                wlr_wins.entry(handle_id).or_default();
            }
        } else if let Some(w) = wlr_wins.get_mut(&obj) {
            let mut r = WlReader::new(body);
            match op {
                WLR_TOPLEVEL_EVENT_TITLE => {
                    if let Some(t) = r.string() {
                        w.title = t;
                    }
                }
                WLR_TOPLEVEL_EVENT_APP_ID => {
                    if let Some(a) = r.string() {
                        w.app_id = a;
                    }
                }
                WLR_TOPLEVEL_EVENT_OUTPUT_ENTER => {
                    if let Some(oid) = r.u32() {
                        w.output_id = Some(oid);
                    }
                }
                WLR_TOPLEVEL_EVENT_OUTPUT_LEAVE => {
                    if let Some(oid) = r.u32()
                        && w.output_id == Some(oid)
                    {
                        w.output_id = None;
                    }
                }
                WLR_TOPLEVEL_EVENT_STATE => {
                    if let Some(states) = r.array_u32() {
                        let mut bits = 0u32;
                        for s in states {
                            match s {
                                WLR_TOPLEVEL_STATE_MAXIMIZED => bits |= PLASMA_WIN_STATE_MAXIMIZED,
                                WLR_TOPLEVEL_STATE_MINIMIZED => bits |= PLASMA_WIN_STATE_MINIMIZED,
                                WLR_TOPLEVEL_STATE_ACTIVATED => bits |= PLASMA_WIN_STATE_ACTIVE,
                                _ => (),
                            }
                        }
                        w.state = bits;
                    }
                }
                WLR_TOPLEVEL_EVENT_CLOSED => {
                    w.closed = true;
                }
                WLR_TOPLEVEL_EVENT_PARENT => {
                    if let Some(parent) = r.u32() {
                        w.parent_obj = (parent != 0).then_some(parent);
                    }
                }
                _ => (),
            }
        } else if Some(obj) == ext_tl_list_id && op == EXT_TOPLEVEL_LIST_EVENT_TOPLEVEL {
            let mut r = WlReader::new(body);
            if let Some(handle_id) = r.u32() {
                ext_win_order.push(handle_id);
                ext_wins.entry(handle_id).or_default();
            }
        } else if let Some(w) = ext_wins.get_mut(&obj) {
            let mut r = WlReader::new(body);
            match op {
                EXT_TOPLEVEL_HANDLE_EVENT_CLOSED => w.closed = true,
                EXT_TOPLEVEL_HANDLE_EVENT_TITLE => {
                    if let Some(t) = r.string() {
                        w.title = t;
                    }
                }
                EXT_TOPLEVEL_HANDLE_EVENT_APP_ID => {
                    if let Some(a) = r.string() {
                        w.app_id = a;
                    }
                }
                EXT_TOPLEVEL_HANDLE_EVENT_IDENTIFIER => {
                    if let Some(id) = r.string()
                        && !id.is_empty()
                    {
                        w.identifier = Some(id);
                    }
                }
                _ => (),
            }
        }
    })?;

    // Collect any remaining toplevel metadata events delivered right after creation.
    if wlr_tl_mgr_id.is_some() || ext_tl_list_id.is_some() {
        let _ = conn.roundtrip(|obj, op, body| {
            if let Some(w) = wlr_wins.get_mut(&obj) {
                let mut r = WlReader::new(body);
                match op {
                    WLR_TOPLEVEL_EVENT_TITLE => {
                        if let Some(t) = r.string() {
                            w.title = t;
                        }
                    }
                    WLR_TOPLEVEL_EVENT_APP_ID => {
                        if let Some(a) = r.string() {
                            w.app_id = a;
                        }
                    }
                    WLR_TOPLEVEL_EVENT_OUTPUT_ENTER => {
                        if let Some(oid) = r.u32() {
                            w.output_id = Some(oid);
                        }
                    }
                    WLR_TOPLEVEL_EVENT_STATE => {
                        if let Some(states) = r.array_u32() {
                            let mut bits = 0u32;
                            for s in states {
                                match s {
                                    WLR_TOPLEVEL_STATE_MAXIMIZED => bits |= PLASMA_WIN_STATE_MAXIMIZED,
                                    WLR_TOPLEVEL_STATE_MINIMIZED => bits |= PLASMA_WIN_STATE_MINIMIZED,
                                    WLR_TOPLEVEL_STATE_ACTIVATED => bits |= PLASMA_WIN_STATE_ACTIVE,
                                    _ => (),
                                }
                            }
                            w.state = bits;
                        }
                    }
                    WLR_TOPLEVEL_EVENT_CLOSED => w.closed = true,
                    WLR_TOPLEVEL_EVENT_PARENT => {
                        if let Some(parent) = r.u32() {
                            w.parent_obj = (parent != 0).then_some(parent);
                        }
                    }
                    _ => (),
                }
            } else if let Some(w) = ext_wins.get_mut(&obj) {
                let mut r = WlReader::new(body);
                match op {
                    EXT_TOPLEVEL_HANDLE_EVENT_CLOSED => w.closed = true,
                    EXT_TOPLEVEL_HANDLE_EVENT_TITLE => {
                        if let Some(t) = r.string() {
                            w.title = t;
                        }
                    }
                    EXT_TOPLEVEL_HANDLE_EVENT_APP_ID => {
                        if let Some(a) = r.string() {
                            w.app_id = a;
                        }
                    }
                    EXT_TOPLEVEL_HANDLE_EVENT_IDENTIFIER => {
                        if let Some(id) = r.string()
                            && !id.is_empty()
                        {
                            w.identifier = Some(id);
                        }
                    }
                    _ => (),
                }
            }
        });
        for &hid in &wlr_win_order {
            let _ = conn.send(hid, WLR_TOPLEVEL_DESTROY, &[]);
        }
        if let Some(mgr) = wlr_tl_mgr_id {
            let _ = conn.send(mgr, WLR_TOPLEVEL_MGR_STOP, &[]);
        }
        for &hid in &ext_win_order {
            let _ = conn.send(hid, EXT_TOPLEVEL_HANDLE_DESTROY, &[]);
        }
        if let Some(list) = ext_tl_list_id {
            let _ = conn.send(list, EXT_TOPLEVEL_LIST_STOP, &[]);
            let _ = conn.send(list, EXT_TOPLEVEL_LIST_DESTROY, &[]);
        }
    }

    let primary_name = output_order.first().cloned();
    let mut outputs: Vec<WaylandOutput> = Vec::new();
    for (idx, oid) in output_ids.into_iter().enumerate() {
        let Some(raw) = raw_outputs.remove(&oid) else {
            continue;
        };
        let rotated = (raw.transform & 1) != 0;
        let (mode_w, mode_h) = if rotated {
            (raw.mode_h, raw.mode_w)
        } else {
            (raw.mode_w, raw.mode_h)
        };
        let (lx, ly) = raw.logical_pos.unwrap_or((raw.geom_x, raw.geom_y));
        let (lw, lh) = raw.logical_size.unwrap_or_else(|| {
            let s = raw.scale.max(1) as u32;
            ((mode_w / s).max(1), (mode_h / s).max(1))
        });
        let pw = if mode_w > 0 {
            mode_w
        } else {
            lw.saturating_mul(raw.scale.max(1) as u32)
        };
        let ph = if mode_h > 0 {
            mode_h
        } else {
            lh.saturating_mul(raw.scale.max(1) as u32)
        };
        if pw == 0 || ph == 0 {
            continue;
        }
        let name = raw
            .wl_name
            .or(raw.xdg_name)
            .unwrap_or_else(|| format!("WL-{}", idx + 1));
        oid_to_name.insert(oid, name.clone());
        let primary = primary_name.as_deref() == Some(name.as_str());
        outputs.push(WaylandOutput {
            global_name: raw.global_name,
            name,
            logical_x: lx,
            logical_y: ly,
            logical_width: lw,
            logical_height: lh,
            physical_width: pw,
            physical_height: ph,
            primary,
            refresh_hz: raw.refresh_hz,
        });
    }
    outputs.sort_by(|a, b| (a.logical_x, a.logical_y, &a.name).cmp(&(b.logical_x, b.logical_y, &b.name)));
    if !outputs.is_empty() && !outputs.iter().any(|o| o.primary) {
        outputs[0].primary = true;
    }

    let (workspace_logical, layout_physical) = if outputs.is_empty() {
        ((0, 0, 1920, 1080), (1920, 1080))
    } else if outputs.len() == 1 {
        let o = &outputs[0];
        (
            (o.logical_x, o.logical_y, o.logical_width, o.logical_height),
            (o.physical_width, o.physical_height),
        )
    } else {
        let min_x = outputs.iter().map(|o| o.logical_x).min().unwrap_or(0);
        let min_y = outputs.iter().map(|o| o.logical_y).min().unwrap_or(0);
        let max_x = outputs
            .iter()
            .map(|o| o.logical_x + o.logical_width as i32)
            .max()
            .unwrap_or(1920);
        let max_y = outputs
            .iter()
            .map(|o| o.logical_y + o.logical_height as i32)
            .max()
            .unwrap_or(1080);
        let total_lw = (max_x - min_x).max(1) as u32;
        let total_lh = (max_y - min_y).max(1) as u32;
        let max_scale = outputs
            .iter()
            .map(|o| o.scale_x().max(o.scale_y()))
            .fold(1.0f64, f64::max);
        let phys_w = ((f64::from(total_lw) * max_scale).round() as u32).max(2);
        let phys_h = ((f64::from(total_lh) * max_scale).round() as u32).max(2);
        ((min_x, min_y, total_lw, total_lh), (phys_w, phys_h))
    };

    // Query KWin windows if org_kde_plasma_window_management is available.
    let mut windows = Vec::new();
    if let Some(wm) = wm_id
        && !window_uuids.is_empty()
    {
        #[derive(Default)]
        struct RawWin {
            uuid: String,
            title: String,
            app_id: String,
            state: u32,
            unmapped: bool,
            parent_obj: Option<u32>,
            geometry: Option<(i32, i32, u32, u32)>,
            client_geometry: Option<(i32, i32, u32, u32)>,
        }
        let mut raw_wins: HashMap<u32, RawWin> = HashMap::new();
        let mut win_ids: Vec<u32> = Vec::new();
        for uuid in window_uuids {
            let wid = conn.alloc_id();
            let mut p = WlBuf::new();
            p.u32(wid);
            p.string(&uuid);
            conn.send(wm, PLASMA_WM_GET_WINDOW_BY_UUID, &p.bytes)?;
            win_ids.push(wid);
            raw_wins.insert(
                wid,
                RawWin {
                    uuid,
                    ..Default::default()
                },
            );
        }
        conn.roundtrip(|obj, op, body| {
            let Some(w) = raw_wins.get_mut(&obj) else {
                return;
            };
            let mut r = WlReader::new(body);
            match op {
                PLASMA_WIN_EVENT_TITLE_CHANGED => {
                    if let Some(t) = r.string() {
                        w.title = t;
                    }
                }
                PLASMA_WIN_EVENT_APP_ID_CHANGED => {
                    if let Some(a) = r.string() {
                        w.app_id = a;
                    }
                }
                PLASMA_WIN_EVENT_STATE_CHANGED => {
                    if let Some(s) = r.u32() {
                        w.state = s;
                    }
                }
                PLASMA_WIN_EVENT_UNMAPPED => {
                    w.unmapped = true;
                }
                PLASMA_WIN_EVENT_PARENT_WINDOW => {
                    if let Some(parent) = r.u32() {
                        w.parent_obj = (parent != 0).then_some(parent);
                    }
                }
                PLASMA_WIN_EVENT_GEOMETRY => {
                    if let (Some(x), Some(y), Some(width), Some(height)) =
                        (r.i32(), r.i32(), r.u32(), r.u32())
                    {
                        w.geometry = Some((x, y, width, height));
                    }
                }
                PLASMA_WIN_EVENT_CLIENT_GEOMETRY => {
                    if let (Some(x), Some(y), Some(width), Some(height)) =
                        (r.i32(), r.i32(), r.u32(), r.u32())
                    {
                        w.client_geometry = Some((x, y, width, height));
                    }
                }
                _ => (),
            }
        })?;
        let obj_to_uuid: HashMap<u32, String> = raw_wins
            .iter()
            .map(|(&obj, w)| (obj, w.uuid.clone()))
            .collect();
        for wid in &win_ids {
            let _ = conn.send(*wid, PLASMA_WIN_DESTROY, &[]);
        }
        for wid in win_ids {
            let Some(w) = raw_wins.remove(&wid) else {
                continue;
            };
            let (lx, ly, lw, lh) = w
                .geometry
                .or(w.client_geometry)
                .unwrap_or((0, 0, 0, 0));
            let cx = lx + (lw / 2) as i32;
            let cy = ly + (lh / 2) as i32;
            let scale = outputs
                .iter()
                .find(|o| {
                    cx >= o.logical_x
                        && cy >= o.logical_y
                        && cx < o.logical_x + o.logical_width as i32
                        && cy < o.logical_y + o.logical_height as i32
                })
                .or_else(|| outputs.first())
                .map(|o| (o.scale_x(), o.scale_y()))
                .unwrap_or((1.0, 1.0));
            let pw = (f64::from(lw) * scale.0).round() as u32;
            let ph = (f64::from(lh) * scale.1).round() as u32;
            let parent_uuid = w
                .parent_obj
                .and_then(|p| obj_to_uuid.get(&p).cloned());
            let id = window_id_from_uuid(&w.uuid);
            windows.push(WaylandWindow {
                uuid: w.uuid,
                id,
                title: w.title,
                app: w.app_id,
                logical_x: lx,
                logical_y: ly,
                logical_width: lw,
                logical_height: lh,
                physical_width: pw,
                physical_height: ph,
                state: w.state,
                unmapped: w.unmapped,
                parent_uuid,
            });
        }
    } else if !wlr_win_order.is_empty() || !ext_win_order.is_empty() {
        let (order, mut map) = if !wlr_win_order.is_empty() {
            (wlr_win_order, wlr_wins)
        } else {
            (ext_win_order, ext_wins)
        };
        let mut seen_keys: HashMap<(String, String), usize> = HashMap::new();
        let mut obj_to_uuid: HashMap<u32, String> = HashMap::new();
        for &hid in &order {
            if let Some(w) = map.get(&hid) {
                let uuid = if let Some(ref ident) = w.identifier {
                    ident.clone()
                } else {
                    let count = seen_keys
                        .entry((w.app_id.clone(), w.title.clone()))
                        .or_insert(0);
                    *count += 1;
                    format!("wlr:{}\0{}\0{}", w.app_id, w.title, *count)
                };
                obj_to_uuid.insert(hid, uuid);
            }
        }
        let ipc_geoms = query_compositor_window_geometries();
        for hid in order {
            let Some(w) = map.remove(&hid) else {
                continue;
            };
            if w.closed {
                continue;
            }
            let uuid = obj_to_uuid.remove(&hid).unwrap_or_else(|| format!("wlr:{hid}"));
            let out = w
                .output_id
                .and_then(|oid| oid_to_name.get(&oid))
                .and_then(|name| outputs.iter().find(|o| o.name == *name))
                .or_else(|| outputs.iter().find(|o| o.primary))
                .or_else(|| outputs.first());
            let (lx, ly, lw, lh) = ipc_geoms
                .iter()
                .find(|g| {
                    (!w.app_id.is_empty() && g.app.eq_ignore_ascii_case(&w.app_id) && g.title == w.title)
                        || (!w.title.is_empty() && g.title == w.title)
                })
                .map(|g| (g.x, g.y, g.width, g.height))
                .unwrap_or_else(|| {
                    out.map(|o| (o.logical_x, o.logical_y, o.logical_width, o.logical_height))
                        .unwrap_or((0, 0, 1920, 1080))
                });
            let scale = out
                .map(|o| (o.scale_x(), o.scale_y()))
                .unwrap_or((1.0, 1.0));
            let pw = (f64::from(lw) * scale.0).round().max(2.0) as u32;
            let ph = (f64::from(lh) * scale.1).round().max(2.0) as u32;
            let parent_uuid = w.parent_obj.and_then(|p| obj_to_uuid.get(&p).cloned());
            let id = window_id_from_uuid(&uuid);
            windows.push(WaylandWindow {
                uuid,
                id,
                title: w.title,
                app: w.app_id,
                logical_x: lx,
                logical_y: ly,
                logical_width: lw,
                logical_height: lh,
                physical_width: pw,
                physical_height: ph,
                state: w.state,
                unmapped: false,
                parent_uuid,
            });
        }
    }

    Ok(WaylandSnapshot {
        outputs,
        windows,
        has_kwin_screencast,
        has_wlr_screencopy,
        workspace_logical,
        layout_physical,
    })
}

#[derive(Clone, Debug)]
struct CompositorWinGeom {
    app: String,
    title: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

fn query_compositor_window_geometries() -> Vec<CompositorWinGeom> {
    // Hyprland IPC via hyprctl -j clients
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
        && let Ok(out) = Command::new("hyprctl")
            .args(["-j", "clients"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        && out.status.success()
        && let Ok(serde_json::Value::Array(items)) = serde_json::from_slice(&out.stdout)
    {
        let mut res = Vec::new();
        for item in items {
            let mapped = item.get("mapped").and_then(|v| v.as_bool()).unwrap_or(true);
            if !mapped {
                continue;
            }
            let app = item
                .get("class")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let x = item.pointer("/at/0").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let y = item.pointer("/at/1").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let w = item.pointer("/size/0").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let h = item.pointer("/size/1").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            if w >= 2 && h >= 2 {
                res.push(CompositorWinGeom {
                    app,
                    title,
                    x,
                    y,
                    width: w,
                    height: h,
                });
            }
        }
        if !res.is_empty() {
            return res;
        }
    }

    // Sway IPC via swaymsg -t get_tree
    if std::env::var_os("SWAYSOCK").is_some_and(|v| !v.is_empty())
        && let Ok(out) = Command::new("swaymsg")
            .args(["-t", "get_tree"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        && out.status.success()
        && let Ok(root) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
    {
        fn walk_sway(node: &serde_json::Value, out: &mut Vec<CompositorWinGeom>) {
            let is_win = node.get("pid").and_then(|v| v.as_i64()).is_some_and(|p| p > 0);
            if is_win {
                let app = node
                    .get("app_id")
                    .and_then(|v| v.as_str())
                    .or_else(|| node.pointer("/window_properties/class").and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_owned();
                let title = node
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                let x = node.pointer("/rect/x").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let y = node.pointer("/rect/y").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let w = node.pointer("/rect/width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                let h = node.pointer("/rect/height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                if w >= 2 && h >= 2 {
                    out.push(CompositorWinGeom {
                        app,
                        title,
                        x,
                        y,
                        width: w,
                        height: h,
                    });
                }
            }
            for key in ["nodes", "floating_nodes"] {
                if let Some(children) = node.get(key).and_then(|v| v.as_array()) {
                    for child in children {
                        walk_sway(child, out);
                    }
                }
            }
        }
        let mut res = Vec::new();
        walk_sway(&root, &mut res);
        if !res.is_empty() {
            return res;
        }
    }

    Vec::new()
}

fn is_wayland_screen_locked() -> bool {
    if std::env::var("IROH_VIEW_DISABLE_DBUS_LOCK_CHECK").as_deref() == Ok("1") {
        return false;
    }
    if let Ok(conn) = Connection::session() {
        // KDE / freedesktop ScreenSaver
        if let Ok(proxy) = Proxy::new(
            &conn,
            "org.freedesktop.ScreenSaver",
            "/ScreenSaver",
            "org.freedesktop.ScreenSaver",
        ) && proxy.call::<_, _, bool>("GetActive", &()).unwrap_or(false)
        {
            return true;
        }
        // GNOME ScreenSaver
        if let Ok(proxy) = Proxy::new(
            &conn,
            "org.gnome.ScreenSaver",
            "/org/gnome/ScreenSaver",
            "org.gnome.ScreenSaver",
        ) && proxy.call::<_, _, bool>("GetActive", &()).unwrap_or(false)
        {
            return true;
        }
    }
    // systemd-logind LockedHint (Sway/swaylock, Hyprland/hyprlock, Niri, COSMIC, GNOME, KDE)
    if let Ok(sys) = Connection::system()
        && let Ok(mgr) = Proxy::new(
            &sys,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
    {
        type Session = (String, u32, String, String, OwnedObjectPath);
        let uid = unsafe { libc::geteuid() };
        if let Ok(sessions) = mgr.call::<_, _, Vec<Session>>("ListSessions", &()) {
            for (_, owner, _, _, path) in sessions {
                if owner != uid {
                    continue;
                }
                let Ok(sess) = Proxy::new(
                    &sys,
                    "org.freedesktop.login1",
                    path,
                    "org.freedesktop.login1.Session",
                ) else {
                    continue;
                };
                if sess.get_property::<String>("Type").as_deref() == Ok("wayland")
                    && sess.get_property::<bool>("LockedHint").unwrap_or(false)
                {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Clone, Debug)]
pub enum CaptureTarget {
    KwinOutput { name: String },
    KwinRegion { x: i32, y: i32, width: u32, height: u32 },
    KwinWindow { uuid: String },
    WlrOutput { name: String },
    WlrLayout,
    Portal { source_kind: String, key: String },
}

#[derive(Clone, Copy, Debug)]
pub struct LogicalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug)]
pub struct WaylandCoordinateMap {
    pub workspace: LogicalRect,
    pub sources: HashMap<u64, LogicalRect>,
}

impl Default for WaylandCoordinateMap {
    fn default() -> Self {
        Self {
            workspace: LogicalRect {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            },
            sources: HashMap::new(),
        }
    }
}

/// High-level Wayland display/session handle mirroring `x11::Display` for `host.rs`.
pub struct WaylandDisplay {
    display_name: String,
    snapshot: Mutex<WaylandSnapshot>,
}

impl WaylandDisplay {
    pub fn open() -> Result<Self> {
        let raw_name = std::env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "wayland-0".into());
        let mut conn = connect_wayland_with_kwin_permissions()?;
        let snap = query_wayland_snapshot(&mut conn)?;
        Ok(Self {
            display_name: format!("wayland:{raw_name}"),
            snapshot: Mutex::new(snap),
        })
    }

    pub fn name(&self) -> String {
        self.display_name.clone()
    }

    pub fn refresh(&self) -> Result<()> {
        let mut conn = WlConn::connect()?;
        let snap = query_wayland_snapshot(&mut conn)?;
        *self.snapshot.lock().unwrap() = snap;
        Ok(())
    }

    pub fn has_kwin_screencast(&self) -> bool {
        self.snapshot.lock().unwrap().has_kwin_screencast
    }

    fn snapshot_sources(snap: &WaylandSnapshot) -> Vec<Source> {
        let (ws_x, ws_y, _, _) = snap.workspace_logical;
        let (layout_w, layout_h) = snap.layout_physical;
        let max_hz = snap.outputs.iter().filter_map(|o| o.refresh_hz).max();
        let primary_hz = snap
            .outputs
            .iter()
            .find(|o| o.primary)
            .and_then(|o| o.refresh_hz)
            .or(max_hz);
        let mut out = vec![Source {
            id: 1,
            title: "Full screen layout".into(),
            app: String::new(),
            kind: "layout".into(),
            x: ws_x,
            y: ws_y,
            width: layout_w,
            height: layout_h,
            parent: None,
            primary: false,
            refresh_hz: max_hz,
        }];
        for o in &snap.outputs {
            out.push(Source {
                id: screen_id_from_name(&o.name),
                title: o.name.clone(),
                app: String::new(),
                kind: "screen".into(),
                x: o.logical_x,
                y: o.logical_y,
                width: o.physical_width,
                height: o.physical_height,
                parent: None,
                primary: o.primary,
                refresh_hz: o.refresh_hz,
            });
        }
        let visible_bounds: Vec<(i32, i32, u32, u32)> = if !snap.outputs.is_empty() {
            snap.outputs
                .iter()
                .map(|o| (o.logical_x, o.logical_y, o.logical_width, o.logical_height))
                .collect()
        } else {
            vec![snap.workspace_logical]
        };
        let uuid_to_id: HashMap<&str, u64> = snap
            .windows
            .iter()
            .map(|w| (w.uuid.as_str(), w.id))
            .collect();
        for w in &snap.windows {
            if w.is_excluded() || w.is_minimized() || w.physical_width < 2 || w.physical_height < 2
            {
                continue;
            }
            if !crate::protocol::rect_intersects_any(
                w.logical_x,
                w.logical_y,
                w.logical_width,
                w.logical_height,
                &visible_bounds,
            ) {
                continue;
            }
            let parent = w
                .parent_uuid
                .as_deref()
                .and_then(|u| uuid_to_id.get(u).copied());
            let cx = i64::from(w.logical_x) + i64::from(w.logical_width) / 2;
            let cy = i64::from(w.logical_y) + i64::from(w.logical_height) / 2;
            let win_hz = snap
                .outputs
                .iter()
                .find_map(|o| {
                    (cx >= i64::from(o.logical_x)
                        && cy >= i64::from(o.logical_y)
                        && cx < i64::from(o.logical_x) + i64::from(o.logical_width)
                        && cy < i64::from(o.logical_y) + i64::from(o.logical_height))
                    .then_some(o.refresh_hz)
                    .flatten()
                })
                .or(primary_hz);
            out.push(Source {
                id: w.id,
                title: w.title.clone(),
                app: w.app.clone(),
                kind: "window".into(),
                x: w.logical_x,
                y: w.logical_y,
                width: w.physical_width,
                height: w.physical_height,
                parent,
                primary: false,
                refresh_hz: win_hz,
            });
        }
        out
    }

    pub fn preferred_refresh_hz(&self) -> Option<u32> {
        let snap = self.snapshot.lock().unwrap();
        snap.outputs
            .iter()
            .find(|o| o.primary)
            .and_then(|o| o.refresh_hz)
            .or_else(|| snap.outputs.iter().filter_map(|o| o.refresh_hz).max())
    }

    pub fn sources(&self) -> Result<Vec<Source>> {
        let _ = self.refresh();
        let snap = self.snapshot.lock().unwrap();
        Ok(Self::snapshot_sources(&snap))
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn monitors(&self) -> Result<Vec<Source>> {
        let snap = self.snapshot.lock().unwrap();
        let mut monitors: Vec<Source> = Self::snapshot_sources(&snap)
            .into_iter()
            .filter(|s| s.kind == "screen")
            .collect();
        monitors.sort_by(|a, b| (a.x, a.y, &a.title).cmp(&(b.x, b.y, &b.title)));
        Ok(monitors)
    }

    pub fn select(&self, selection: &Selection) -> Result<Vec<Source>> {
        let all = self.sources()?;
        Self::select_from(&all, selection)
    }

    fn select_from(all: &[Source], selection: &Selection) -> Result<Vec<Source>> {
        let mut selected: Vec<Source> = match selection {
            Selection::App(app) => {
                let win_indices: Vec<usize> = all
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.kind == "window")
                    .map(|(i, _)| i)
                    .collect();
                let pairs: Vec<(&str, &str)> = win_indices
                    .iter()
                    .map(|&i| (all[i].app.as_str(), all[i].title.as_str()))
                    .collect();
                crate::protocol::match_app_indices(&pairs, app)
                    .into_iter()
                    .map(|k| all[win_indices[k]].clone())
                    .collect()
            }
            _ => all
                .iter()
                .filter(|s| match selection {
                    Selection::Window(id) => s.id == *id && s.kind == "window",
                    Selection::App(_) => unreachable!(),
                    Selection::Screen(name) => s.kind == "screen" && s.title == *name,
                    Selection::Layout => s.kind == "layout",
                })
                .cloned()
                .collect(),
        };
        if selected.is_empty()
            && let Selection::Screen(name) = selection
        {
            let mut screens: Vec<Source> = all
                .iter()
                .filter(|s| s.kind == "screen")
                .cloned()
                .collect();
            screens.sort_by(|a, b| (a.x, a.y, &a.title).cmp(&(b.x, b.y, &b.title)));
            if name.eq_ignore_ascii_case("primary") {
                if let Some(primary) = screens
                    .iter()
                    .find(|s| s.primary)
                    .cloned()
                    .or_else(|| screens.into_iter().next())
                {
                    selected.push(primary);
                }
            } else if let Ok(index) = name.parse::<usize>()
                && index >= 1
                && let Some(screen) = screens.get(index - 1)
            {
                selected.push(screen.clone());
            }
        }
        if matches!(selection, Selection::App(_)) {
            loop {
                let old = selected.len();
                for source in all {
                    if !selected.iter().any(|s| s.id == source.id)
                        && source
                            .parent
                            .is_some_and(|p| selected.iter().any(|s| s.id == p))
                    {
                        selected.push(source.clone());
                    }
                }
                if selected.len() == old {
                    break;
                }
            }
        }
        ensure!(
            selected.len() <= MAX_SOURCES,
            "more than {MAX_SOURCES} sources selected"
        );
        Ok(selected)
    }

    fn inspect_empty_snapshot_status(snap: &WaylandSnapshot, selection: &Selection) -> StreamStatus {
        match selection {
            Selection::Screen(name) => StreamStatus::ScreenUnavailable { name: name.clone() },
            Selection::Window(id) => {
                if let Some(win) = snap.windows.iter().find(|w| w.id == *id && !w.unmapped) {
                    StreamStatus::WindowMinimized {
                        id: *id,
                        title: win.title.clone(),
                    }
                } else {
                    StreamStatus::WindowClosed { id: *id }
                }
            }
            Selection::App(app) => {
                let candidates: Vec<&WaylandWindow> = snap
                    .windows
                    .iter()
                    .filter(|w| !w.is_excluded())
                    .collect();
                let pairs: Vec<(&str, &str)> = candidates
                    .iter()
                    .map(|w| (w.app.as_str(), w.title.as_str()))
                    .collect();
                if !crate::protocol::match_app_indices(&pairs, app).is_empty() {
                    StreamStatus::AppMinimized { app: app.clone() }
                } else {
                    StreamStatus::WaitingForApp { app: app.clone() }
                }
            }
            Selection::Layout => StreamStatus::Active,
        }
    }

    fn resolve_snapshot_selection(
        snap: &WaylandSnapshot,
        selection: &Selection,
        locked: bool,
    ) -> Result<(Vec<Source>, Vec<Source>, StreamStatus)> {
        let all = Self::snapshot_sources(snap);
        let selected = Self::select_from(&all, selection)?;
        let locker = locked.then(|| "Wayland lock screen".to_owned());
        let empty_status = if selected.is_empty() && !locked {
            Self::inspect_empty_snapshot_status(snap, selection)
        } else {
            StreamStatus::Active
        };
        let (effective, status) = crate::protocol::resolve_effective_selection(
            selection,
            &all,
            selected,
            locker,
            false,
            empty_status,
        );
        Ok((all, effective, status))
    }

    pub fn resolve_selection(
        &self,
        selection: &Selection,
    ) -> Result<(Vec<Source>, Vec<Source>, StreamStatus)> {
        let _ = self.refresh();
        let snap = self.snapshot.lock().unwrap();
        Self::resolve_snapshot_selection(&snap, selection, is_wayland_screen_locked())
    }

    pub fn is_screen_locked(&self) -> bool {
        is_wayland_screen_locked()
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn inspect_selection_status(
        &self,
        selection: &Selection,
        selected: &[Source],
    ) -> StreamStatus {
        let snap = self.snapshot.lock().unwrap();
        if is_wayland_screen_locked() {
            return StreamStatus::ScreenLocked {
                locker: "Wayland lock screen".into(),
            };
        }
        if !selected.is_empty() {
            return StreamStatus::Active;
        }
        Self::inspect_empty_snapshot_status(&snap, selection)
    }

    pub fn wake_display(&self) -> Result<()> {
        let Ok(conn) = Connection::session() else {
            return Ok(());
        };
        if let Ok(proxy) = Proxy::new(
            &conn,
            "org.freedesktop.ScreenSaver",
            "/ScreenSaver",
            "org.freedesktop.ScreenSaver",
        ) && proxy.call::<_, _, ()>("SimulateUserActivity", &()).is_ok()
        {
            return Ok(());
        }
        if let Ok(proxy) = Proxy::new(
            &conn,
            "org.gnome.ScreenSaver",
            "/org/gnome/ScreenSaver",
            "org.gnome.ScreenSaver",
        ) && proxy.call::<_, _, ()>("SimulateUserActivity", &()).is_ok()
        {
            return Ok(());
        }
        Ok(())
    }

    fn restore_wlr_toplevels(&self, targets: &[(String, String)], maximize: bool) -> Result<usize> {
        if targets.is_empty() {
            return Ok(0);
        }
        let mut conn = WlConn::connect()?;
        let Some(mgr_g) = conn.find_global("zwlr_foreign_toplevel_manager_v1").cloned() else {
            return Ok(0);
        };
        let seat_id = if let Some(sg) = conn.find_global("wl_seat").cloned() {
            Some(conn.bind(sg.name, &sg.interface, sg.version.min(7))?)
        } else {
            None
        };
        let mgr_id = conn.bind(mgr_g.name, &mgr_g.interface, mgr_g.version.min(3))?;
        #[derive(Default)]
        struct Entry {
            app: String,
            title: String,
            closed: bool,
        }
        let mut handles: HashMap<u32, Entry> = HashMap::new();
        let mut order: Vec<u32> = Vec::new();
        let on_ev = |obj: u32,
                     op: u16,
                     body: &[u8],
                     handles: &mut HashMap<u32, Entry>,
                     order: &mut Vec<u32>| {
            if obj == mgr_id && op == WLR_TOPLEVEL_MGR_EVENT_TOPLEVEL {
                let mut r = WlReader::new(body);
                if let Some(hid) = r.u32() {
                    order.push(hid);
                    handles.entry(hid).or_default();
                }
            } else if let Some(e) = handles.get_mut(&obj) {
                let mut r = WlReader::new(body);
                match op {
                    WLR_TOPLEVEL_EVENT_TITLE => {
                        if let Some(t) = r.string() {
                            e.title = t;
                        }
                    }
                    WLR_TOPLEVEL_EVENT_APP_ID => {
                        if let Some(a) = r.string() {
                            e.app = a;
                        }
                    }
                    WLR_TOPLEVEL_EVENT_CLOSED => e.closed = true,
                    _ => (),
                }
            }
        };
        conn.roundtrip(|o, op, b| on_ev(o, op, b, &mut handles, &mut order))?;
        conn.roundtrip(|o, op, b| on_ev(o, op, b, &mut handles, &mut order))?;

        let mut count = 0usize;
        for &hid in &order {
            let Some(e) = handles.get(&hid) else { continue };
            if e.closed {
                continue;
            }
            if targets
                .iter()
                .any(|(app, title)| e.app.eq_ignore_ascii_case(app) && (title.is_empty() || e.title == *title))
            {
                let _ = conn.send(hid, WLR_TOPLEVEL_UNSET_MINIMIZED, &[]);
                if maximize {
                    let _ = conn.send(hid, WLR_TOPLEVEL_SET_MAXIMIZED, &[]);
                }
                if let Some(seat) = seat_id {
                    let mut p = WlBuf::new();
                    p.u32(seat);
                    let _ = conn.send(hid, WLR_TOPLEVEL_ACTIVATE, &p.bytes);
                }
                count += 1;
            }
            let _ = conn.send(hid, WLR_TOPLEVEL_DESTROY, &[]);
        }
        let _ = conn.send(mgr_id, WLR_TOPLEVEL_MGR_STOP, &[]);
        let _ = conn.roundtrip(|_, _, _| {});
        Ok(count)
    }

    fn set_kwin_window_state(&self, uuids: &[String], maximize: bool) -> Result<usize> {
        if uuids.is_empty() {
            return Ok(0);
        }
        let mut conn = connect_wayland_with_kwin_permissions()?;
        let Some(g) = conn.find_global("org_kde_plasma_window_management").cloned() else {
            return Ok(0);
        };
        if g.version < 17 {
            return Ok(0);
        }
        let wm = conn.bind(g.name, &g.interface, g.version.min(21))?;
        let mut flags = PLASMA_WIN_STATE_MINIMIZED | PLASMA_WIN_STATE_ACTIVE;
        let mut state = PLASMA_WIN_STATE_ACTIVE;
        if maximize {
            flags |= PLASMA_WIN_STATE_MAXIMIZED;
            state |= PLASMA_WIN_STATE_MAXIMIZED;
        }
        let mut count = 0usize;
        for uuid in uuids {
            let wid = conn.alloc_id();
            let mut p = WlBuf::new();
            p.u32(wid);
            p.string(uuid);
            conn.send(wm, PLASMA_WM_GET_WINDOW_BY_UUID, &p.bytes)?;
            let mut sp = WlBuf::new();
            sp.u32(flags);
            sp.u32(state);
            conn.send(wid, PLASMA_WIN_SET_STATE, &sp.bytes)?;
            let _ = conn.send(wid, PLASMA_WIN_DESTROY, &[]);
            count += 1;
        }
        conn.roundtrip(|_, _, _| {})?;
        Ok(count)
    }

    pub fn restore_window(&self, id: u64, maximize: bool) -> Result<()> {
        let found = self
            .snapshot
            .lock()
            .unwrap()
            .windows
            .iter()
            .find(|w| w.id == id && !w.unmapped)
            .map(|w| (w.uuid.clone(), w.app.clone(), w.title.clone()));
        if let Some((uuid, app, title)) = found {
            if self.set_kwin_window_state(&[uuid], maximize)? == 0 {
                let _ = self.restore_wlr_toplevels(&[(app, title)], maximize)?;
            }
        }
        Ok(())
    }

    pub fn restore_app(&self, app: &str, maximize: bool) -> Result<usize> {
        let matches: Vec<(String, String, String)> = {
            let snap = self.snapshot.lock().unwrap();
            let candidates: Vec<&WaylandWindow> = snap
                .windows
                .iter()
                .filter(|w| !w.is_excluded())
                .collect();
            let pairs: Vec<(&str, &str)> = candidates
                .iter()
                .map(|w| (w.app.as_str(), w.title.as_str()))
                .collect();
            crate::protocol::match_app_indices(&pairs, app)
                .into_iter()
                .map(|i| {
                    (
                        candidates[i].uuid.clone(),
                        candidates[i].app.clone(),
                        candidates[i].title.clone(),
                    )
                })
                .collect()
        };
        let uuids: Vec<String> = matches.iter().map(|(u, _, _)| u.clone()).collect();
        let restored = self.set_kwin_window_state(&uuids, maximize)?;
        if restored > 0 {
            return Ok(restored);
        }
        let targets: Vec<(String, String)> =
            matches.into_iter().map(|(_, a, t)| (a, t)).collect();
        self.restore_wlr_toplevels(&targets, maximize)
    }

    pub fn capture_target_for(&self, source: &Source, force_pipewire: bool) -> CaptureTarget {
        let snap = self.snapshot.lock().unwrap();
        let portal_target = CaptureTarget::Portal {
            source_kind: source.kind.clone(),
            key: match source.kind.as_str() {
                "screen" => format!("screen-{}", source.title),
                "layout" => "layout".into(),
                "window" => {
                    if !source.app.is_empty() {
                        format!("app-{}", source.app)
                    } else {
                        "window".into()
                    }
                }
                _ => "default".into(),
            },
        };
        if snap.has_kwin_screencast {
            return match source.kind.as_str() {
                "screen" => CaptureTarget::KwinOutput {
                    name: source.title.clone(),
                },
                "layout" => {
                    if snap.outputs.len() == 1 {
                        CaptureTarget::KwinOutput {
                            name: snap.outputs[0].name.clone(),
                        }
                    } else if !snap.outputs.is_empty() {
                        let (x, y, width, height) = snap.workspace_logical;
                        CaptureTarget::KwinRegion {
                            x,
                            y,
                            width,
                            height,
                        }
                    } else {
                        portal_target
                    }
                }
                "window" => {
                    if let Some(win) = snap.windows.iter().find(|w| w.id == source.id) {
                        CaptureTarget::KwinWindow {
                            uuid: win.uuid.clone(),
                        }
                    } else {
                        portal_target
                    }
                }
                _ => portal_target,
            };
        }
        if !force_pipewire && snap.has_wlr_screencopy {
            match source.kind.as_str() {
                "screen" => {
                    return CaptureTarget::WlrOutput {
                        name: source.title.clone(),
                    };
                }
                "layout" if !snap.outputs.is_empty() => {
                    return if snap.outputs.len() == 1 {
                        CaptureTarget::WlrOutput {
                            name: snap.outputs[0].name.clone(),
                        }
                    } else {
                        CaptureTarget::WlrLayout
                    };
                }
                _ => (),
            }
        }
        portal_target
    }

    pub fn coordinate_map(&self) -> WaylandCoordinateMap {
        let snap = self.snapshot.lock().unwrap();
        let (wx, wy, ww, wh) = snap.workspace_logical;
        let workspace = LogicalRect {
            x: f64::from(wx),
            y: f64::from(wy),
            width: f64::from(ww.max(1)),
            height: f64::from(wh.max(1)),
        };
        let mut sources = HashMap::new();
        sources.insert(1, workspace);
        for o in &snap.outputs {
            sources.insert(
                screen_id_from_name(&o.name),
                LogicalRect {
                    x: f64::from(o.logical_x),
                    y: f64::from(o.logical_y),
                    width: f64::from(o.logical_width.max(1)),
                    height: f64::from(o.logical_height.max(1)),
                },
            );
        }
        for w in &snap.windows {
            if !w.unmapped && w.logical_width > 0 && w.logical_height > 0 {
                sources.insert(
                    w.id,
                    LogicalRect {
                        x: f64::from(w.logical_x),
                        y: f64::from(w.logical_y),
                        width: f64::from(w.logical_width),
                        height: f64::from(w.logical_height),
                    },
                );
            }
        }
        WaylandCoordinateMap { workspace, sources }
    }
}

// ============================================================================
// KWin Fake Input + /dev/uinput Wayland Input Sink
// ============================================================================

struct KwinFakeInput {
    conn: WlConn,
    obj_id: u32,
    version: u32,
    keys: HashSet<u16>,
    keysyms: HashSet<u32>,
    buttons: HashSet<u32>,
    touches: HashSet<u32>,
}

impl KwinFakeInput {
    fn open() -> Result<Self> {
        let mut conn = connect_wayland_with_kwin_permissions()?;
        let g = conn
            .find_global("org_kde_kwin_fake_input")
            .cloned()
            .context("org_kde_kwin_fake_input not advertised by compositor")?;
        ensure!(g.version >= 4, "org_kde_kwin_fake_input version {} too old", g.version);
        let version = g.version.min(6);
        let obj_id = conn.bind(g.name, &g.interface, version)?;
        let mut p = WlBuf::new();
        p.string("iroh-view");
        p.string("Remote desktop keyboard, pointer, and touch input");
        conn.send(obj_id, FAKE_INPUT_AUTHENTICATE, &p.bytes)?;
        conn.roundtrip(|_, _, _| {})?;
        Ok(Self {
            conn,
            obj_id,
            version,
            keys: HashSet::new(),
            keysyms: HashSet::new(),
            buttons: HashSet::new(),
            touches: HashSet::new(),
        })
    }

    fn drain(&mut self) {
        while let Ok(Some(_)) = self.conn.try_read_event() {}
    }

    fn move_abs(&mut self, logical_x: f64, logical_y: f64) -> Result<()> {
        self.drain();
        let mut p = WlBuf::new();
        p.fixed(logical_x);
        p.fixed(logical_y);
        self.conn
            .send(self.obj_id, FAKE_INPUT_POINTER_MOTION_ABSOLUTE, &p.bytes)
    }

    fn button(&mut self, x11_button: u32, down: bool) -> Result<()> {
        self.drain();
        match x11_button {
            1 => self.linux_button(0x110, down), // BTN_LEFT
            2 => self.linux_button(0x112, down), // BTN_MIDDLE
            3 => self.linux_button(0x111, down), // BTN_RIGHT
            4 if down => self.axis(0, -15.0),
            5 if down => self.axis(0, 15.0),
            6 if down => self.axis(1, -15.0),
            7 if down => self.axis(1, 15.0),
            4..=7 => Ok(()),
            8 => self.linux_button(0x113, down), // BTN_SIDE
            9 => self.linux_button(0x114, down), // BTN_EXTRA
            _ => Ok(()),
        }
    }

    fn linux_button(&mut self, code: u32, down: bool) -> Result<()> {
        let mut p = WlBuf::new();
        p.u32(code);
        p.u32(u32::from(down));
        self.conn.send(self.obj_id, FAKE_INPUT_BUTTON, &p.bytes)?;
        if down {
            self.buttons.insert(code);
        } else {
            self.buttons.remove(&code);
        }
        Ok(())
    }

    fn axis(&mut self, axis: u32, value: f64) -> Result<()> {
        let mut p = WlBuf::new();
        p.u32(axis);
        p.fixed(value);
        self.conn.send(self.obj_id, FAKE_INPUT_AXIS, &p.bytes)
    }

    fn key(&mut self, keysym: u64, down: bool) -> Result<()> {
        self.drain();
        if let Some(evdev) = crate::uinput::keysym_to_evdev(keysym) {
            let mut p = WlBuf::new();
            p.u32(u32::from(evdev));
            p.u32(u32::from(down));
            self.conn
                .send(self.obj_id, FAKE_INPUT_KEYBOARD_KEY, &p.bytes)?;
            if down {
                self.keys.insert(evdev);
            } else {
                self.keys.remove(&evdev);
            }
            return Ok(());
        }
        if self.version >= 6 && keysym <= u64::from(u32::MAX) {
            let sym = keysym as u32;
            let mut p = WlBuf::new();
            p.u32(sym);
            p.u32(u32::from(down));
            self.conn
                .send(self.obj_id, FAKE_INPUT_KEYBOARD_KEYSYM, &p.bytes)?;
            if down {
                self.keysyms.insert(sym);
            } else {
                self.keysyms.remove(&sym);
            }
        }
        Ok(())
    }

    fn touch_down(&mut self, id: u32, logical_x: f64, logical_y: f64) -> Result<()> {
        self.drain();
        let mut p = WlBuf::new();
        p.u32(id);
        p.fixed(logical_x);
        p.fixed(logical_y);
        self.conn.send(self.obj_id, FAKE_INPUT_TOUCH_DOWN, &p.bytes)?;
        self.touches.insert(id);
        Ok(())
    }

    fn touch_motion(&mut self, id: u32, logical_x: f64, logical_y: f64) -> Result<()> {
        self.drain();
        let mut p = WlBuf::new();
        p.u32(id);
        p.fixed(logical_x);
        p.fixed(logical_y);
        self.conn.send(self.obj_id, FAKE_INPUT_TOUCH_MOTION, &p.bytes)
    }

    fn touch_up(&mut self, id: u32) -> Result<()> {
        self.drain();
        let mut p = WlBuf::new();
        p.u32(id);
        self.conn.send(self.obj_id, FAKE_INPUT_TOUCH_UP, &p.bytes)?;
        self.touches.remove(&id);
        Ok(())
    }

    fn touch_cancel(&mut self) -> Result<()> {
        self.drain();
        self.touches.clear();
        self.conn.send(self.obj_id, FAKE_INPUT_TOUCH_CANCEL, &[])?;
        self.conn.send(self.obj_id, FAKE_INPUT_TOUCH_FRAME, &[])
    }

    fn touch_frame(&mut self) -> Result<()> {
        self.drain();
        self.conn.send(self.obj_id, FAKE_INPUT_TOUCH_FRAME, &[])
    }

    fn release_all(&mut self) {
        if !self.touches.is_empty() {
            let _ = self.touch_cancel();
        }
        let keys: Vec<u16> = self.keys.drain().collect();
        for code in keys {
            let mut p = WlBuf::new();
            p.u32(u32::from(code));
            p.u32(0);
            let _ = self
                .conn
                .send(self.obj_id, FAKE_INPUT_KEYBOARD_KEY, &p.bytes);
        }
        if self.version >= 6 {
            let syms: Vec<u32> = self.keysyms.drain().collect();
            for sym in syms {
                let mut p = WlBuf::new();
                p.u32(sym);
                p.u32(0);
                let _ = self
                    .conn
                    .send(self.obj_id, FAKE_INPUT_KEYBOARD_KEYSYM, &p.bytes);
            }
        }
        let buttons: Vec<u32> = self.buttons.drain().collect();
        for b in buttons {
            let mut p = WlBuf::new();
            p.u32(b);
            p.u32(0);
            let _ = self.conn.send(self.obj_id, FAKE_INPUT_BUTTON, &p.bytes);
        }
    }
}

impl Drop for KwinFakeInput {
    fn drop(&mut self) {
        self.release_all();
        if self.version >= 5 {
            let _ = self.conn.send(self.obj_id, FAKE_INPUT_DESTROY, &[]);
        }
    }
}

/// Generate the host's default XKB keymap string via `libxkbcommon.so.0` for
/// `zwp_virtual_keyboard_v1::keymap`.
fn build_default_xkb_keymap() -> Result<Vec<u8>> {
    unsafe {
        let handle = libc::dlopen(c"libxkbcommon.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        ensure!(!handle.is_null(), "libxkbcommon.so.0 unavailable");
        let sym = |name: &CStr| -> Result<*mut c_void> {
            let p = libc::dlsym(handle, name.as_ptr());
            ensure!(!p.is_null(), "missing xkbcommon symbol {:?}", name);
            Ok(p)
        };
        let ctx_new: unsafe extern "C" fn(u32) -> *mut c_void =
            std::mem::transmute(sym(c"xkb_context_new")?);
        let ctx_unref: unsafe extern "C" fn(*mut c_void) =
            std::mem::transmute(sym(c"xkb_context_unref")?);
        let km_new: unsafe extern "C" fn(*mut c_void, *const c_void, u32) -> *mut c_void =
            std::mem::transmute(sym(c"xkb_keymap_new_from_names")?);
        let km_unref: unsafe extern "C" fn(*mut c_void) =
            std::mem::transmute(sym(c"xkb_keymap_unref")?);
        let km_str: unsafe extern "C" fn(*mut c_void, u32) -> *mut c_char =
            std::mem::transmute(sym(c"xkb_keymap_get_as_string")?);

        let ctx = ctx_new(0);
        if ctx.is_null() {
            libc::dlclose(handle);
            bail!("xkb_context_new failed");
        }
        let km = km_new(ctx, ptr::null(), 0);
        if km.is_null() {
            ctx_unref(ctx);
            libc::dlclose(handle);
            bail!("xkb_keymap_new_from_names failed");
        }
        let raw = km_str(km, 1); // XKB_KEYMAP_FORMAT_TEXT_V1 = 1
        let bytes = if !raw.is_null() {
            let slice = CStr::from_ptr(raw).to_bytes_with_nul().to_vec();
            libc::free(raw.cast());
            Ok(slice)
        } else {
            Err(anyhow::anyhow!("xkb_keymap_get_as_string failed"))
        };
        km_unref(km);
        ctx_unref(ctx);
        libc::dlclose(handle);
        bytes
    }
}

/// Native Wayland virtual input via `zwlr_virtual_pointer_manager_v1` and
/// `zwp_virtual_keyboard_manager_v1` (Sway, Hyprland, River, LabWC, Wayfire, Niri, COSMIC).
struct WlrVirtualInput {
    conn: WlConn,
    pointer_id: Option<u32>,
    keyboard_id: Option<u32>,
    started: Instant,
    keys: HashSet<u16>,
    buttons: HashSet<u32>,
    mods_depressed: u32,
    mods_locked: u32,
}

impl WlrVirtualInput {
    fn open() -> Result<Self> {
        let mut conn = WlConn::connect()?;
        let vptr_g = conn.find_global("zwlr_virtual_pointer_manager_v1").cloned();
        let vkbd_g = conn.find_global("zwp_virtual_keyboard_manager_v1").cloned();
        let seat_g = conn.find_global("wl_seat").cloned();
        ensure!(
            vptr_g.is_some() || vkbd_g.is_some(),
            "compositor does not advertise zwlr_virtual_pointer_manager_v1 or zwp_virtual_keyboard_manager_v1"
        );
        let seat_id = if let Some(sg) = seat_g {
            Some(conn.bind(sg.name, &sg.interface, sg.version.min(7))?)
        } else {
            None
        };

        let pointer_id = if let Some(g) = vptr_g {
            let mgr = conn.bind(g.name, &g.interface, g.version.min(2))?;
            let pid = conn.alloc_id();
            let mut p = WlBuf::new();
            p.u32(seat_id.unwrap_or(0));
            p.u32(pid);
            conn.send(mgr, WLR_VPTR_MGR_CREATE, &p.bytes)?;
            Some(pid)
        } else {
            None
        };

        let keyboard_id = if let (Some(g), Some(seat)) = (vkbd_g, seat_id) {
            let mgr = conn.bind(g.name, &g.interface, g.version.min(1))?;
            let kid = conn.alloc_id();
            let mut p = WlBuf::new();
            p.u32(seat);
            p.u32(kid);
            conn.send(mgr, ZWP_VKBD_MGR_CREATE, &p.bytes)?;
            match build_default_xkb_keymap() {
                Ok(km_bytes) => {
                    let memfd = create_memfd(c"iroh-view-keymap", km_bytes.len())?;
                    let written = unsafe {
                        libc::pwrite(
                            memfd.as_raw_fd(),
                            km_bytes.as_ptr().cast(),
                            km_bytes.len(),
                            0,
                        )
                    };
                    ensure!(
                        written == km_bytes.len() as isize,
                        "write XKB keymap to memfd failed"
                    );
                    let mut kp = WlBuf::new();
                    kp.u32(1); // WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1
                    kp.u32(km_bytes.len() as u32);
                    conn.send_with_fd(kid, ZWP_VKBD_KEYMAP, &kp.bytes, memfd.as_raw_fd())?;
                    Some(kid)
                }
                Err(e) => {
                    eprintln!("Virtual keyboard keymap setup failed ({e:#}); keyboard disabled");
                    let _ = conn.send(kid, ZWP_VKBD_DESTROY, &[]);
                    None
                }
            }
        } else {
            None
        };

        ensure!(
            pointer_id.is_some() || keyboard_id.is_some(),
            "failed to create wlroots virtual pointer or keyboard"
        );
        conn.roundtrip(|_, _, _| {})?;
        Ok(Self {
            conn,
            pointer_id,
            keyboard_id,
            started: Instant::now(),
            keys: HashSet::new(),
            buttons: HashSet::new(),
            mods_depressed: 0,
            mods_locked: 0,
        })
    }

    fn time_ms(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    fn drain(&mut self) {
        while let Ok(Some(_)) = self.conn.try_read_event() {}
    }

    fn move_abs(&mut self, rel_x: u32, rel_y: u32, extent_x: u32, extent_y: u32) -> Result<()> {
        let Some(pid) = self.pointer_id else {
            return Ok(());
        };
        self.drain();
        let mut p = WlBuf::new();
        p.u32(self.time_ms());
        p.u32(rel_x.min(extent_x.saturating_sub(1)));
        p.u32(rel_y.min(extent_y.saturating_sub(1)));
        p.u32(extent_x.max(1));
        p.u32(extent_y.max(1));
        self.conn.send(pid, WLR_VPTR_MOTION_ABS, &p.bytes)?;
        self.conn.send(pid, WLR_VPTR_FRAME, &[])
    }

    fn button(&mut self, x11_button: u32, down: bool) -> Result<()> {
        let Some(pid) = self.pointer_id else {
            return Ok(());
        };
        self.drain();
        match x11_button {
            1 => self.linux_button(pid, 0x110, down), // BTN_LEFT
            2 => self.linux_button(pid, 0x112, down), // BTN_MIDDLE
            3 => self.linux_button(pid, 0x111, down), // BTN_RIGHT
            4 if down => self.axis(pid, 0, -15.0),
            5 if down => self.axis(pid, 0, 15.0),
            6 if down => self.axis(pid, 1, -15.0),
            7 if down => self.axis(pid, 1, 15.0),
            4..=7 => Ok(()),
            8 => self.linux_button(pid, 0x113, down), // BTN_SIDE
            9 => self.linux_button(pid, 0x114, down), // BTN_EXTRA
            _ => Ok(()),
        }
    }

    fn linux_button(&mut self, pid: u32, code: u32, down: bool) -> Result<()> {
        let mut p = WlBuf::new();
        p.u32(self.time_ms());
        p.u32(code);
        p.u32(u32::from(down));
        self.conn.send(pid, WLR_VPTR_BUTTON, &p.bytes)?;
        self.conn.send(pid, WLR_VPTR_FRAME, &[])?;
        if down {
            self.buttons.insert(code);
        } else {
            self.buttons.remove(&code);
        }
        Ok(())
    }

    fn axis(&mut self, pid: u32, axis: u32, value: f64) -> Result<()> {
        let mut sp = WlBuf::new();
        sp.u32(0); // WL_POINTER_AXIS_SOURCE_WHEEL
        let _ = self.conn.send(pid, WLR_VPTR_AXIS_SOURCE, &sp.bytes);
        let mut p = WlBuf::new();
        p.u32(self.time_ms());
        p.u32(axis);
        p.fixed(value);
        self.conn.send(pid, WLR_VPTR_AXIS, &p.bytes)?;
        self.conn.send(pid, WLR_VPTR_FRAME, &[])
    }

    fn modifier_bit(evdev: u16) -> Option<u32> {
        match evdev {
            42 | 54 => Some(1 << 0),     // Shift
            29 | 97 => Some(1 << 2),     // Control
            56 | 100 => Some(1 << 3),    // Alt / Mod1
            125 | 126 => Some(1 << 6),   // Super / Mod4
            _ => None,
        }
    }

    fn key(&mut self, keysym: u64, down: bool) -> Result<()> {
        let Some(kid) = self.keyboard_id else {
            return Ok(());
        };
        let Some(evdev) = crate::uinput::keysym_to_evdev(keysym) else {
            return Ok(());
        };
        self.drain();
        let mut p = WlBuf::new();
        p.u32(self.time_ms());
        p.u32(u32::from(evdev));
        p.u32(u32::from(down));
        self.conn.send(kid, ZWP_VKBD_KEY, &p.bytes)?;
        if down {
            self.keys.insert(evdev);
        } else {
            self.keys.remove(&evdev);
        }
        let mut mods_changed = false;
        if let Some(bit) = Self::modifier_bit(evdev) {
            let next = if down {
                self.mods_depressed | bit
            } else {
                self.mods_depressed & !bit
            };
            if next != self.mods_depressed {
                self.mods_depressed = next;
                mods_changed = true;
            }
        } else if evdev == 58 && down {
            // CapsLock toggle
            self.mods_locked ^= 1 << 1;
            mods_changed = true;
        }
        if mods_changed {
            let mut mp = WlBuf::new();
            mp.u32(self.mods_depressed);
            mp.u32(0);
            mp.u32(self.mods_locked);
            mp.u32(0);
            self.conn.send(kid, ZWP_VKBD_MODIFIERS, &mp.bytes)?;
        }
        Ok(())
    }

    fn release_all(&mut self) {
        let now = self.time_ms();
        if let Some(kid) = self.keyboard_id {
            let keys: Vec<u16> = self.keys.drain().collect();
            for code in keys {
                let mut p = WlBuf::new();
                p.u32(now);
                p.u32(u32::from(code));
                p.u32(0);
                let _ = self.conn.send(kid, ZWP_VKBD_KEY, &p.bytes);
            }
            if self.mods_depressed != 0 {
                self.mods_depressed = 0;
                let mut mp = WlBuf::new();
                mp.u32(0);
                mp.u32(0);
                mp.u32(self.mods_locked);
                mp.u32(0);
                let _ = self.conn.send(kid, ZWP_VKBD_MODIFIERS, &mp.bytes);
            }
        }
        if let Some(pid) = self.pointer_id {
            let buttons: Vec<u32> = self.buttons.drain().collect();
            for b in buttons {
                let mut p = WlBuf::new();
                p.u32(now);
                p.u32(b);
                p.u32(0);
                let _ = self.conn.send(pid, WLR_VPTR_BUTTON, &p.bytes);
                let _ = self.conn.send(pid, WLR_VPTR_FRAME, &[]);
            }
        }
    }
}

impl Drop for WlrVirtualInput {
    fn drop(&mut self) {
        self.release_all();
        if let Some(pid) = self.pointer_id {
            let _ = self.conn.send(pid, WLR_VPTR_DESTROY, &[]);
        }
        if let Some(kid) = self.keyboard_id {
            let _ = self.conn.send(kid, ZWP_VKBD_DESTROY, &[]);
        }
    }
}

/// Wayland remote input sink combining KWin `org_kde_kwin_fake_input`, wlroots virtual
/// pointer/keyboard (`zwlr_virtual_pointer_manager_v1` + `zwp_virtual_keyboard_manager_v1`),
/// and kernel `/dev/uinput` (works on GNOME/Mutter, lock screens, and as universal fallback).
pub struct WaylandInputSink {
    fake_input: Option<KwinFakeInput>,
    wlr_input: Option<WlrVirtualInput>,
    uinput: Option<crate::uinput::UinputSink>,
    coords: WaylandCoordinateMap,
    screen_locked: bool,
    display_asleep: bool,
    last_wake: Option<Instant>,
}

impl WaylandInputSink {
    pub fn open() -> Result<Self> {
        let coords = WaylandDisplay::open()
            .map(|d| d.coordinate_map())
            .unwrap_or_default();
        let fake_input = match KwinFakeInput::open() {
            Ok(fi) => {
                eprintln!("KWin Wayland fake-input backend active");
                Some(fi)
            }
            Err(_) => None,
        };
        let wlr_input = if fake_input.is_none() {
            match WlrVirtualInput::open() {
                Ok(wi) => {
                    eprintln!("Wayland virtual pointer/keyboard input backend active");
                    Some(wi)
                }
                Err(_) => None,
            }
        } else {
            None
        };
        let uinput = match crate::uinput::UinputSink::open() {
            Ok(u) => {
                eprintln!("Kernel /dev/uinput Wayland input backend active");
                Some(u)
            }
            Err(e) => {
                if fake_input.is_none() && wlr_input.is_none() {
                    bail!(
                        "no Wayland input backend available (compositor lacks KWin fake-input and wlroots virtual input, and /dev/uinput failed: {e:#}; grant uinput access via the 'input' group or udev rule)"
                    );
                }
                None
            }
        };
        Ok(Self {
            fake_input,
            wlr_input,
            uinput,
            coords,
            screen_locked: false,
            display_asleep: false,
            last_wake: None,
        })
    }

    pub fn refresh_coordinates(&mut self) {
        if let Ok(d) = WaylandDisplay::open() {
            self.coords = d.coordinate_map();
        }
    }

    pub fn set_stream_status(&mut self, status: &StreamStatus) {
        let next_locked = matches!(status, StreamStatus::ScreenLocked { .. });
        let next_asleep = matches!(status, StreamStatus::DisplayAsleep);
        if next_locked != self.screen_locked {
            if let Some(fi) = &mut self.fake_input {
                fi.release_all();
            }
            if let Some(wi) = &mut self.wlr_input {
                wi.release_all();
            }
            if let Some(u) = &mut self.uinput {
                u.release_all();
            }
            self.screen_locked = next_locked;
        }
        self.display_asleep = next_asleep;
    }

    fn map_to_logical(&self, source: &Source, x: i32, y: i32) -> (f64, f64) {
        let rect = self
            .coords
            .sources
            .get(&source.id)
            .copied()
            .unwrap_or(LogicalRect {
                x: f64::from(source.x),
                y: f64::from(source.y),
                width: f64::from(source.width.max(1)),
                height: f64::from(source.height.max(1)),
            });
        let w = source.width.max(1) as f64;
        let h = source.height.max(1) as f64;
        let clamped_x = f64::from(x.clamp(0, source.width.saturating_sub(1) as i32));
        let clamped_y = f64::from(y.clamp(0, source.height.saturating_sub(1) as i32));
        (
            rect.x + (clamped_x / w) * rect.width,
            rect.y + (clamped_y / h) * rect.height,
        )
    }

    pub fn apply(&mut self, input: &Input, sources: &[Source]) {
        if matches!(input, Input::ReleaseAll) {
            if let Some(fi) = &mut self.fake_input {
                fi.release_all();
            }
            if let Some(wi) = &mut self.wlr_input {
                wi.release_all();
            }
            if let Some(u) = &mut self.uinput {
                u.release_all();
            }
            return;
        }
        if (self.display_asleep || self.screen_locked)
            && self
                .last_wake
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
        {
            if let Ok(d) = WaylandDisplay::open() {
                let _ = d.wake_display();
            }
            self.last_wake = Some(Instant::now());
        }
        let source_id = match input {
            Input::Motion { source, .. }
            | Input::Button { source, .. }
            | Input::Key { source, .. }
            | Input::Touch {
                source,
                phase: TouchPhase::Down | TouchPhase::Motion,
                ..
            } => Some(*source),
            Input::Touch {
                phase: TouchPhase::Up | TouchPhase::Cancel | TouchPhase::Frame,
                ..
            }
            | Input::GamepadConnect { .. }
            | Input::GamepadState { .. }
            | Input::GamepadDisconnect { .. }
            | Input::ReleaseAll => None,
        };
        let source = source_id.and_then(|id| sources.iter().find(|s| s.id == id));
        if source_id.is_some() && source.is_none() {
            return;
        }

        // Handle touchscreen events strictly via native multitouch backends (KWin fake_input
        // touch or dedicated /dev/uinput MT Type-B virtual touchscreen), keeping mouse/touchpad
        // pointer devices strictly separate.
        if let Input::Touch {
            id,
            phase,
            x,
            y,
            major,
            minor,
            orientation,
            pressure,
            ..
        } = input
        {
            let use_fake_touch =
                self.fake_input.is_some() && (!self.screen_locked || self.uinput.is_none());
            if use_fake_touch {
                let mut failed = false;
                let tid = *id as u32;
                match phase {
                    TouchPhase::Down => {
                        let (lx, ly) = self.map_to_logical(source.unwrap(), *x, *y);
                        if let Some(fi) = &mut self.fake_input
                            && fi.touch_down(tid, lx, ly).is_err()
                        {
                            failed = true;
                        }
                    }
                    TouchPhase::Motion => {
                        let (lx, ly) = self.map_to_logical(source.unwrap(), *x, *y);
                        if let Some(fi) = &mut self.fake_input
                            && fi.touch_motion(tid, lx, ly).is_err()
                        {
                            failed = true;
                        }
                    }
                    TouchPhase::Up => {
                        if let Some(fi) = &mut self.fake_input
                            && fi.touch_up(tid).is_err()
                        {
                            failed = true;
                        }
                    }
                    TouchPhase::Cancel => {
                        if let Some(fi) = &mut self.fake_input
                            && fi.touch_cancel().is_err()
                        {
                            failed = true;
                        }
                    }
                    TouchPhase::Frame => {
                        if let Some(fi) = &mut self.fake_input
                            && fi.touch_frame().is_err()
                        {
                            failed = true;
                        }
                    }
                }
                if !failed {
                    return;
                }
                eprintln!("KWin fake-input touch failed; falling back to /dev/uinput touchscreen");
                self.fake_input = None;
            }

            let mapped_logical = match phase {
                TouchPhase::Down | TouchPhase::Motion => {
                    Some(self.map_to_logical(source.unwrap(), *x, *y))
                }
                _ => None,
            };
            let ws = self.coords.workspace;
            if let Some(u) = &mut self.uinput
                && u.ensure_touchscreen()
            {
                let ws_w = ws.width.round().max(1.0) as u32;
                let ws_h = ws.height.round().max(1.0) as u32;
                let props = crate::uinput::TouchContactProps {
                    major: *major,
                    minor: *minor,
                    orientation: *orientation,
                    pressure: *pressure,
                };
                match phase {
                    TouchPhase::Down => {
                        let (lx, ly) = mapped_logical.unwrap();
                        let rel_x = (lx - ws.x).round() as i32;
                        let rel_y = (ly - ws.y).round() as i32;
                        let _ = u.touch_down(*id, rel_x, rel_y, ws_w, ws_h, props);
                    }
                    TouchPhase::Motion => {
                        let (lx, ly) = mapped_logical.unwrap();
                        let rel_x = (lx - ws.x).round() as i32;
                        let rel_y = (ly - ws.y).round() as i32;
                        let _ = u.touch_motion(*id, rel_x, rel_y, ws_w, ws_h, props);
                    }
                    TouchPhase::Up => {
                        let _ = u.touch_up(*id);
                    }
                    TouchPhase::Cancel => {
                        u.touch_cancel();
                    }
                    TouchPhase::Frame => {
                        let _ = u.touch_frame();
                    }
                }
            }
            return;
        }

        // Prefer KWin fake_input on unlocked KWin desktops for exact logical coordinates and
        // native keysym fallback; use /dev/uinput on lock screens.
        let use_fake_input = self.fake_input.is_some() && (!self.screen_locked || self.uinput.is_none());
        if use_fake_input {
            let mut failed = false;
            match input {
                Input::Motion { x, y, .. } => {
                    let (lx, ly) = self.map_to_logical(source.unwrap(), *x, *y);
                    if let Some(fi) = &mut self.fake_input
                        && fi.move_abs(lx, ly).is_err()
                    {
                        failed = true;
                    }
                }
                Input::Button { button, down, .. } if (1..=9).contains(button) => {
                    if let Some(fi) = &mut self.fake_input
                        && fi.button(*button, *down).is_err()
                    {
                        failed = true;
                    }
                }
                Input::Key { keysym, down, .. } => {
                    if let Some(fi) = &mut self.fake_input
                        && fi.key(*keysym, *down).is_err()
                    {
                        failed = true;
                    }
                }
                _ => (),
            }
            if !failed {
                return;
            }
            eprintln!("KWin fake-input failed; falling back to /dev/uinput");
            self.fake_input = None;
        }

        let ws = self.coords.workspace;
        let use_wlr_input = self.wlr_input.is_some() && (!self.screen_locked || self.uinput.is_none());
        if use_wlr_input {
            let mut failed = false;
            let mut handled = false;
            match input {
                Input::Motion { x, y, .. } => {
                    if self.wlr_input.as_ref().is_some_and(|w| w.pointer_id.is_some()) {
                        let (lx, ly) = self.map_to_logical(source.unwrap(), *x, *y);
                        let rel_x = (lx - ws.x).round().max(0.0) as u32;
                        let rel_y = (ly - ws.y).round().max(0.0) as u32;
                        let ws_w = ws.width.round().max(1.0) as u32;
                        let ws_h = ws.height.round().max(1.0) as u32;
                        handled = true;
                        if let Some(wi) = &mut self.wlr_input
                            && wi.move_abs(rel_x, rel_y, ws_w, ws_h).is_err()
                        {
                            failed = true;
                        }
                    }
                }
                Input::Button { button, down, .. } if (1..=9).contains(button) => {
                    if self.wlr_input.as_ref().is_some_and(|w| w.pointer_id.is_some()) {
                        handled = true;
                        if let Some(wi) = &mut self.wlr_input
                            && wi.button(*button, *down).is_err()
                        {
                            failed = true;
                        }
                    }
                }
                Input::Key { keysym, down, .. } => {
                    if self.wlr_input.as_ref().is_some_and(|w| w.keyboard_id.is_some()) {
                        handled = true;
                        if let Some(wi) = &mut self.wlr_input
                            && wi.key(*keysym, *down).is_err()
                        {
                            failed = true;
                        }
                    }
                }
                _ => (),
            }
            if handled && !failed {
                return;
            }
            if failed {
                eprintln!("Wayland virtual input failed; falling back to /dev/uinput");
                self.wlr_input = None;
            }
        }

        match input {
            Input::Motion { x, y, .. } => {
                let (lx, ly) = self.map_to_logical(source.unwrap(), *x, *y);
                let rel_x = (lx - ws.x).round() as i32;
                let rel_y = (ly - ws.y).round() as i32;
                let ws_w = ws.width.round().max(1.0) as u32;
                let ws_h = ws.height.round().max(1.0) as u32;
                if let Some(u) = &mut self.uinput {
                    let _ = u.move_abs(rel_x, rel_y, ws_w, ws_h);
                }
            }
            Input::Button { button, down, .. } if (1..=9).contains(button) => {
                if let Some(u) = &mut self.uinput {
                    let _ = u.button(*button, *down);
                }
            }
            Input::Key { keysym, down, .. } => {
                if let Some(code) = crate::uinput::keysym_to_evdev(*keysym)
                    && let Some(u) = &mut self.uinput
                {
                    let _ = u.key(code, *down);
                }
            }
            _ => (),
        }
    }
}

// ============================================================================
// PipeWire FFI & SPA Pod negotiation
// ============================================================================

// Verified ABI constants from pipewire-0.3 / spa-0.2 headers.
const PW_ID_ANY: u32 = u32::MAX;
const PW_VERSION_STREAM_EVENTS: u32 = 2;
const PW_DIRECTION_INPUT: u32 = 0;
const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;

const SPA_TYPE_ID: u32 = 3;
const SPA_TYPE_INT: u32 = 4;
const SPA_TYPE_LONG: u32 = 5;
const SPA_TYPE_RECTANGLE: u32 = 10;
const SPA_TYPE_FRACTION: u32 = 11;
const SPA_TYPE_OBJECT: u32 = 15;
const SPA_TYPE_CHOICE: u32 = 19;

const SPA_CHOICE_RANGE: u32 = 1;
const SPA_CHOICE_ENUM: u32 = 3;
const SPA_CHOICE_FLAGS: u32 = 4;

const SPA_TYPE_OBJECT_FORMAT: u32 = 262_147;
const SPA_TYPE_OBJECT_PARAM_BUFFERS: u32 = 262_148;
const SPA_TYPE_OBJECT_PARAM_META: u32 = 262_149;

const SPA_PARAM_ENUM_FORMAT: u32 = 3;
const SPA_PARAM_FORMAT: u32 = 4;
const SPA_PARAM_BUFFERS: u32 = 5;
const SPA_PARAM_META: u32 = 6;

const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
const SPA_FORMAT_VIDEO_FORMAT: u32 = 131_073;
const SPA_FORMAT_VIDEO_MODIFIER: u32 = 131_074;
const SPA_FORMAT_VIDEO_SIZE: u32 = 131_075;
const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 131_076;

const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;

const SPA_PARAM_BUFFERS_BUFFERS: u32 = 1;
const SPA_PARAM_BUFFERS_DATA_TYPE: u32 = 6;

const SPA_PARAM_META_TYPE: u32 = 1;
const SPA_PARAM_META_SIZE: u32 = 2;

const SPA_META_CURSOR: u32 = 5;

const SPA_POD_PROP_FLAG_DONT_FIXATE: u32 = 1 << 4;

const SPA_VIDEO_FORMAT_RGBX: u32 = 7;
const SPA_VIDEO_FORMAT_BGRX: u32 = 8;
const SPA_VIDEO_FORMAT_XRGB: u32 = 9;
const SPA_VIDEO_FORMAT_XBGR: u32 = 10;
const SPA_VIDEO_FORMAT_RGBA: u32 = 11;
const SPA_VIDEO_FORMAT_BGRA: u32 = 12;
const SPA_VIDEO_FORMAT_ARGB: u32 = 13;
const SPA_VIDEO_FORMAT_ABGR: u32 = 14;

const SPA_CHUNK_FLAG_CORRUPTED: i32 = 1 << 0;

const SPA_DATA_MEM_PTR: u32 = 1;
const SPA_DATA_MEM_FD: u32 = 2;
const SPA_DATA_DMABUF: u32 = 3;

const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

#[repr(C)]
struct SpaHook {
    link: [*mut c_void; 2],
    cb: [*mut c_void; 2],
    removed: *mut c_void,
    priv_: *mut c_void,
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct SpaData {
    data_type: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaMeta {
    meta_type: u32,
    size: u32,
    data: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct SpaPoint {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct SpaRectangle {
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct SpaMetaCursor {
    id: u32,
    flags: u32,
    position: SpaPoint,
    hotspot: SpaPoint,
    bitmap_offset: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct SpaMetaBitmap {
    format: u32,
    size: SpaRectangle,
    stride: i32,
    offset: u32,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut SpaMeta,
    datas: *mut SpaData,
}

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
    time: u64,
}

#[repr(C)]
struct PwStreamEvents {
    version: u32,
    _pad: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<unsafe extern "C" fn(*mut c_void)>,
    command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
}

struct PwLib {
    _lib: *mut c_void,
    init: unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char),
    thread_loop_new: unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void,
    thread_loop_start: unsafe extern "C" fn(*mut c_void) -> c_int,
    thread_loop_stop: unsafe extern "C" fn(*mut c_void),
    thread_loop_lock: unsafe extern "C" fn(*mut c_void),
    thread_loop_unlock: unsafe extern "C" fn(*mut c_void),
    thread_loop_get_loop: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    thread_loop_destroy: unsafe extern "C" fn(*mut c_void),
    context_new: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
    context_connect: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
    context_connect_fd: unsafe extern "C" fn(*mut c_void, c_int, *mut c_void, usize) -> *mut c_void,
    context_destroy: unsafe extern "C" fn(*mut c_void),
    core_disconnect: unsafe extern "C" fn(*mut c_void) -> c_int,
    properties_new: unsafe extern "C" fn(*const c_char, ...) -> *mut c_void,
    properties_set: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
    stream_new: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> *mut c_void,
    stream_add_listener:
        unsafe extern "C" fn(*mut c_void, *mut SpaHook, *const PwStreamEvents, *mut c_void),
    stream_connect: unsafe extern "C" fn(
        *mut c_void,
        u32,
        u32,
        u32,
        *mut *const c_void,
        u32,
    ) -> c_int,
    stream_update_params: unsafe extern "C" fn(*mut c_void, *mut *const c_void, u32) -> c_int,
    stream_dequeue_buffer: unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer,
    stream_queue_buffer: unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int,
    stream_destroy: unsafe extern "C" fn(*mut c_void),
}

unsafe impl Send for PwLib {}
unsafe impl Sync for PwLib {}

static PW: OnceLock<Result<PwLib, String>> = OnceLock::new();

fn pw() -> Result<&'static PwLib> {
    let res = PW.get_or_init(|| unsafe {
        let lib = libc::dlopen(
            c"libpipewire-0.3.so.0".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        if lib.is_null() {
            return Err("libpipewire-0.3.so.0 not found".into());
        }
        macro_rules! sym {
            ($name:literal) => {{
                let p = libc::dlsym(lib, concat!($name, "\0").as_ptr().cast());
                if p.is_null() {
                    libc::dlclose(lib);
                    return Err(format!("libpipewire-0.3.so.0 missing {}", $name));
                }
                std::mem::transmute(p)
            }};
        }
        let api = PwLib {
            _lib: lib,
            init: sym!("pw_init"),
            thread_loop_new: sym!("pw_thread_loop_new"),
            thread_loop_start: sym!("pw_thread_loop_start"),
            thread_loop_stop: sym!("pw_thread_loop_stop"),
            thread_loop_lock: sym!("pw_thread_loop_lock"),
            thread_loop_unlock: sym!("pw_thread_loop_unlock"),
            thread_loop_get_loop: sym!("pw_thread_loop_get_loop"),
            thread_loop_destroy: sym!("pw_thread_loop_destroy"),
            context_new: sym!("pw_context_new"),
            context_connect: sym!("pw_context_connect"),
            context_connect_fd: sym!("pw_context_connect_fd"),
            context_destroy: sym!("pw_context_destroy"),
            core_disconnect: sym!("pw_core_disconnect"),
            properties_new: sym!("pw_properties_new"),
            properties_set: sym!("pw_properties_set"),
            stream_new: sym!("pw_stream_new"),
            stream_add_listener: sym!("pw_stream_add_listener"),
            stream_connect: sym!("pw_stream_connect"),
            stream_update_params: sym!("pw_stream_update_params"),
            stream_dequeue_buffer: sym!("pw_stream_dequeue_buffer"),
            stream_queue_buffer: sym!("pw_stream_queue_buffer"),
            stream_destroy: sym!("pw_stream_destroy"),
        };
        (api.init)(ptr::null_mut(), ptr::null_mut());
        Ok(api)
    });
    match res {
        Ok(lib) => Ok(lib),
        Err(e) => bail!("{e}"),
    }
}

#[cfg(test)]
pub fn pipewire_available() -> bool {
    pw().is_ok()
}

/// Non-interactive check whether `org.freedesktop.portal.ScreenCast` is reachable on the session bus.
#[allow(dead_code)]
pub fn portal_available() -> bool {
    let Ok(conn) = Connection::session() else {
        return false;
    };
    let Ok(proxy) = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    ) else {
        return false;
    };
    proxy.get_property::<u32>("version").is_ok()
}

// --- Minimal 8-byte-aligned SPA Pod builder & parser ---

struct PodBuf {
    words: Vec<u32>,
}

impl PodBuf {
    fn new() -> Self {
        Self {
            words: Vec::with_capacity(128),
        }
    }

    fn pad8(&mut self) {
        if !self.words.len().is_multiple_of(2) {
            self.words.push(0);
        }
    }

    fn push_u32(&mut self, v: u32) {
        self.words.push(v);
    }

    fn push_u64(&mut self, v: u64) {
        self.words.push(v as u32);
        self.words.push((v >> 32) as u32);
    }

    fn begin_object(&mut self, obj_type: u32, id: u32) -> usize {
        let size_idx = self.words.len();
        self.push_u32(0); // body size in bytes (patched in end_object)
        self.push_u32(SPA_TYPE_OBJECT);
        self.push_u32(obj_type);
        self.push_u32(id);
        size_idx
    }

    fn end_object(&mut self, size_idx: usize) {
        let body_bytes = (self.words.len() - (size_idx + 2)) * 4;
        self.words[size_idx] = body_bytes as u32;
        self.pad8();
    }

    fn prop_id(&mut self, key: u32, val: u32) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(4);
        self.push_u32(SPA_TYPE_ID);
        self.push_u32(val);
        self.pad8();
    }

    fn prop_long(&mut self, key: u32, val: u64) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(8);
        self.push_u32(SPA_TYPE_LONG);
        self.push_u64(val);
        self.pad8();
    }

    fn prop_rect(&mut self, key: u32, w: u32, h: u32) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(8);
        self.push_u32(SPA_TYPE_RECTANGLE);
        self.push_u32(w);
        self.push_u32(h);
        self.pad8();
    }

    fn prop_enum_ids(&mut self, key: u32, vals: &[u32]) {
        self.push_u32(key);
        self.push_u32(0);
        let body_bytes = 16 + vals.len() * 4;
        self.push_u32(body_bytes as u32);
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_ENUM);
        self.push_u32(0);
        self.push_u32(4);
        self.push_u32(SPA_TYPE_ID);
        for &v in vals {
            self.push_u32(v);
        }
        self.pad8();
    }

    fn prop_flags_int(&mut self, key: u32, mask: i32) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(20); // choice header(16) + 1 int(4)
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_FLAGS);
        self.push_u32(0);
        self.push_u32(4);
        self.push_u32(SPA_TYPE_INT);
        self.push_u32(mask as u32);
        self.pad8();
    }

    fn prop_range_int(&mut self, key: u32, def: i32, min: i32, max: i32) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(28); // choice header(16) + 3 ints(12)
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_RANGE);
        self.push_u32(0);
        self.push_u32(4);
        self.push_u32(SPA_TYPE_INT);
        self.push_u32(def as u32);
        self.push_u32(min as u32);
        self.push_u32(max as u32);
        self.pad8();
    }

    fn prop_range_rect(&mut self, key: u32, def: (u32, u32), min: (u32, u32), max: (u32, u32)) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(40); // choice header(16) + 3 rects(24)
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_RANGE);
        self.push_u32(0);
        self.push_u32(8);
        self.push_u32(SPA_TYPE_RECTANGLE);
        for (w, h) in [def, min, max] {
            self.push_u32(w);
            self.push_u32(h);
        }
        self.pad8();
    }

    fn prop_range_frac(&mut self, key: u32, def: (u32, u32), min: (u32, u32), max: (u32, u32)) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(40);
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_RANGE);
        self.push_u32(0);
        self.push_u32(8);
        self.push_u32(SPA_TYPE_FRACTION);
        for (n, d) in [def, min, max] {
            self.push_u32(n);
            self.push_u32(d);
        }
        self.pad8();
    }

    fn prop_dmabuf_modifier_unfixated(&mut self) {
        // Advertise linear (0) and implicit (INVALID) with DONT_FIXATE so compositors that
        // support tiled modifiers can present their full choice list for fixation.
        self.push_u32(SPA_FORMAT_VIDEO_MODIFIER);
        self.push_u32(SPA_POD_PROP_FLAG_DONT_FIXATE);
        self.push_u32(32); // choice header(16) + 2 longs(16)
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_ENUM);
        self.push_u32(0);
        self.push_u32(8);
        self.push_u32(SPA_TYPE_LONG);
        self.push_u64(0);
        self.push_u64(DRM_FORMAT_MOD_INVALID);
        self.pad8();
    }

    fn as_ptr(&self) -> *const c_void {
        self.words.as_ptr().cast()
    }
}

fn build_enum_format_pod(fps: u32, with_dmabuf_modifier: bool) -> PodBuf {
    let mut b = PodBuf::new();
    let obj = b.begin_object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT);
    b.prop_id(SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
    b.prop_id(SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
    b.prop_enum_ids(
        SPA_FORMAT_VIDEO_FORMAT,
        &[
            SPA_VIDEO_FORMAT_BGRX,
            SPA_VIDEO_FORMAT_BGRX,
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBX,
            SPA_VIDEO_FORMAT_RGBA,
        ],
    );
    if with_dmabuf_modifier {
        b.prop_dmabuf_modifier_unfixated();
    }
    b.prop_range_rect(SPA_FORMAT_VIDEO_SIZE, (1920, 1080), (1, 1), (7680, 4320));
    b.prop_range_frac(SPA_FORMAT_VIDEO_FRAMERATE, (fps, 1), (0, 1), (240, 1));
    b.end_object(obj);
    b
}

fn build_fixated_format_pod(fmt: NegotiatedFormat, fps: u32) -> PodBuf {
    let mut b = PodBuf::new();
    let obj = b.begin_object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT);
    b.prop_id(SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
    b.prop_id(SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
    b.prop_id(SPA_FORMAT_VIDEO_FORMAT, fmt.spa_format);
    b.prop_long(SPA_FORMAT_VIDEO_MODIFIER, fmt.modifier);
    b.prop_rect(SPA_FORMAT_VIDEO_SIZE, fmt.width, fmt.height);
    b.prop_range_frac(SPA_FORMAT_VIDEO_FRAMERATE, (fps, 1), (0, 1), (240, 1));
    b.end_object(obj);
    b
}

fn build_param_buffers_pod(allow_dmabuf: bool) -> PodBuf {
    let mut b = PodBuf::new();
    let obj = b.begin_object(SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS);
    b.prop_range_int(SPA_PARAM_BUFFERS_BUFFERS, 4, 2, 8);
    let mask = if allow_dmabuf {
        (1 << SPA_DATA_DMABUF) | (1 << SPA_DATA_MEM_FD) | (1 << SPA_DATA_MEM_PTR)
    } else {
        (1 << SPA_DATA_MEM_FD) | (1 << SPA_DATA_MEM_PTR)
    };
    b.prop_flags_int(SPA_PARAM_BUFFERS_DATA_TYPE, mask);
    b.end_object(obj);
    b
}

fn build_param_meta_cursor_pod() -> PodBuf {
    let mut b = PodBuf::new();
    let obj = b.begin_object(SPA_TYPE_OBJECT_PARAM_META, SPA_PARAM_META);
    b.prop_id(SPA_PARAM_META_TYPE, SPA_META_CURSOR);
    let header =
        (std::mem::size_of::<SpaMetaCursor>() + std::mem::size_of::<SpaMetaBitmap>()) as i32;
    // Accept any compositor cursor buffer up to 512x512 RGBA (covers 4x HiDPI cursors).
    b.prop_range_int(
        SPA_PARAM_META_SIZE,
        header + 64 * 64 * 4,
        header,
        header + 512 * 512 * 4,
    );
    b.end_object(obj);
    b
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NegotiatedFormat {
    spa_format: u32,
    width: u32,
    height: u32,
    modifier: u64,
    has_modifier: bool,
    modifier_needs_fixate: bool,
}

impl NegotiatedFormat {
    fn drm_fourcc(&self) -> u32 {
        match self.spa_format {
            SPA_VIDEO_FORMAT_BGRA => u32::from_le_bytes(*b"AR24"),
            SPA_VIDEO_FORMAT_BGRX => u32::from_le_bytes(*b"XR24"),
            SPA_VIDEO_FORMAT_RGBA => u32::from_le_bytes(*b"AB24"),
            SPA_VIDEO_FORMAT_RGBX => u32::from_le_bytes(*b"XB24"),
            _ => u32::from_le_bytes(*b"XR24"),
        }
    }
}

unsafe fn parse_format_pod(pod: *const c_void) -> Option<NegotiatedFormat> {
    if pod.is_null() {
        return None;
    }
    let words = unsafe { std::slice::from_raw_parts(pod.cast::<u32>(), 4) };
    let body_size = words[0] as usize;
    let pod_type = words[1];
    if pod_type != SPA_TYPE_OBJECT || body_size < 8 {
        return None;
    }
    let total_words = (8 + body_size) / 4;
    let data = unsafe { std::slice::from_raw_parts(pod.cast::<u32>(), total_words) };
    let mut fmt = NegotiatedFormat {
        spa_format: SPA_VIDEO_FORMAT_BGRX,
        width: 0,
        height: 0,
        modifier: DRM_FORMAT_MOD_INVALID,
        has_modifier: false,
        modifier_needs_fixate: false,
    };
    let trace = std::env::var_os("IROH_VIEW_TRACE").is_some();
    let mut idx = 4usize; // skip pod(2) + obj_body(2)
    while idx + 4 <= data.len() {
        let key = data[idx];
        let flags = data[idx + 1];
        let val_size = data[idx + 2] as usize;
        let val_type = data[idx + 3];
        let val_start = idx + 4;
        let val_words = val_size.div_ceil(4);
        if val_start + val_words > data.len() {
            break;
        }
        if trace {
            eprintln!("  pod prop: key={key} flags=0x{flags:x} val_type={val_type} val_size={val_size}");
        }
        match (key, val_type) {
            (SPA_FORMAT_VIDEO_FORMAT, SPA_TYPE_ID) if val_words >= 1 => {
                fmt.spa_format = data[val_start];
            }
            (SPA_FORMAT_VIDEO_FORMAT, SPA_TYPE_CHOICE) if val_words >= 5 => {
                if data[val_start + 3] == SPA_TYPE_ID {
                    fmt.spa_format = data[val_start + 4];
                }
            }
            (SPA_FORMAT_VIDEO_SIZE, SPA_TYPE_RECTANGLE) if val_words >= 2 => {
                fmt.width = data[val_start];
                fmt.height = data[val_start + 1];
            }
            (SPA_FORMAT_VIDEO_SIZE, SPA_TYPE_CHOICE) if val_words >= 6 => {
                if data[val_start + 3] == SPA_TYPE_RECTANGLE {
                    fmt.width = data[val_start + 4];
                    fmt.height = data[val_start + 5];
                }
            }
            (SPA_FORMAT_VIDEO_MODIFIER, SPA_TYPE_LONG) if val_words >= 2 => {
                fmt.modifier = u64::from(data[val_start]) | (u64::from(data[val_start + 1]) << 32);
                fmt.has_modifier = true;
                fmt.modifier_needs_fixate = (flags & SPA_POD_PROP_FLAG_DONT_FIXATE) != 0;
            }
            (SPA_FORMAT_VIDEO_MODIFIER, SPA_TYPE_CHOICE) if val_words >= 6 => {
                // Choice body: [choice_type, flags, child_size, child_type, vals...]
                let choice_type = data[val_start];
                let child_size = data[val_start + 2] as usize;
                let child_type = data[val_start + 3];
                if child_type == SPA_TYPE_LONG && child_size == 8 {
                    let count = (val_words - 4) / 2;
                    let mut chosen = DRM_FORMAT_MOD_INVALID;
                    let mut saw_linear = false;
                    for i in 0..count {
                        let lo = data[val_start + 4 + i * 2];
                        let hi = data[val_start + 4 + i * 2 + 1];
                        let m = u64::from(lo) | (u64::from(hi) << 32);
                        if i == 0 {
                            chosen = m;
                        }
                        if m == 0 {
                            saw_linear = true;
                        }
                    }
                    if saw_linear {
                        chosen = 0;
                    }
                    fmt.modifier = chosen;
                    fmt.has_modifier = true;
                    fmt.modifier_needs_fixate =
                        choice_type != 0 || (flags & SPA_POD_PROP_FLAG_DONT_FIXATE) != 0;
                }
            }
            _ => (),
        }
        let next_bytes = (val_start * 4 + val_size + 7) & !7;
        idx = next_bytes / 4;
    }
    (fmt.width > 0 && fmt.height > 0).then_some(fmt)
}

struct PwDmaLease {
    descriptor: ffi::AVDRMFrameDescriptor,
    _fds: Vec<OwnedFd>,
}

unsafe extern "C" fn free_pw_dma_lease(opaque: *mut libc::c_void, _: *mut u8) {
    unsafe { drop(Box::from_raw(opaque.cast::<PwDmaLease>())) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PipeWireCursorMode {
    Metadata,
    Embedded,
    Hidden,
}

#[derive(Default)]
struct PipeWireCursorState {
    shape: Option<CursorShapeData>,
    shape_gen: u64,
    pos: Option<(i32, i32)>,
    hidden: bool,
}

struct StreamState {
    stream: *mut c_void,
    fps: u32,
    allow_dmabuf: AtomicBool,
    want_cursor_meta: bool,
    format: Mutex<NegotiatedFormat>,
    latest: Mutex<Option<CapturedFrame>>,
    cursor: Mutex<PipeWireCursorState>,
    cond: Condvar,
    error: Mutex<Option<String>>,
    stopped: AtomicBool,
}

unsafe impl Send for StreamState {}
unsafe impl Sync for StreamState {}

unsafe extern "C" fn on_state_changed(
    data: *mut c_void,
    old: c_int,
    state: c_int,
    error: *const c_char,
) {
    let st = unsafe { &*(data as *const StreamState) };
    if std::env::var_os("IROH_VIEW_TRACE").is_some() {
        let err_s = if error.is_null() {
            ""
        } else {
            unsafe { CStr::from_ptr(error).to_str().unwrap_or("") }
        };
        eprintln!("pw state_changed: {old} -> {state} err={err_s:?}");
    }
    if state < 0 {
        let msg = if error.is_null() {
            "PipeWire stream error".to_string()
        } else {
            unsafe { CStr::from_ptr(error).to_string_lossy().into_owned() }
        };
        *st.error.lock().unwrap() = Some(msg);
        st.cond.notify_all();
    }
}

unsafe extern "C" fn on_param_changed(data: *mut c_void, id: u32, param: *const c_void) {
    if std::env::var_os("IROH_VIEW_TRACE").is_some() {
        eprintln!("pw param_changed: id={id} null={}", param.is_null());
    }
    if id != SPA_PARAM_FORMAT || param.is_null() {
        return;
    }
    let st = unsafe { &*(data as *const StreamState) };
    let Some(fmt) = (unsafe { parse_format_pod(param) }) else {
        if std::env::var_os("IROH_VIEW_TRACE").is_some() {
            eprintln!("pw param_changed: parse_format_pod returned None");
        }
        return;
    };
    if std::env::var_os("IROH_VIEW_TRACE").is_some() {
        eprintln!("pw param_changed parsed: {fmt:?}");
    }
    let Ok(lib) = pw() else { return };
    if fmt.modifier_needs_fixate {
        let pod_fixated = build_fixated_format_pod(fmt, st.fps);
        let pod_mem = build_enum_format_pod(st.fps, false);
        let mut ptrs = [pod_fixated.as_ptr(), pod_mem.as_ptr()];
        unsafe {
            let _ = (lib.stream_update_params)(st.stream, ptrs.as_mut_ptr(), ptrs.len() as c_uint);
        }
        return;
    }
    *st.format.lock().unwrap() = fmt;
    let use_dmabuf = st.allow_dmabuf.load(Ordering::Acquire) && fmt.has_modifier;
    let buf_pod = build_param_buffers_pod(use_dmabuf);
    if st.want_cursor_meta {
        let meta_cursor_pod = build_param_meta_cursor_pod();
        let mut ptrs = [buf_pod.as_ptr(), meta_cursor_pod.as_ptr()];
        unsafe {
            let _ = (lib.stream_update_params)(st.stream, ptrs.as_mut_ptr(), ptrs.len() as c_uint);
        }
    } else {
        let mut ptrs = [buf_pod.as_ptr()];
        unsafe {
            let _ = (lib.stream_update_params)(st.stream, ptrs.as_mut_ptr(), 1);
        }
    }
}

fn convert_spa_cursor_bitmap(
    format: u32,
    width: usize,
    height: usize,
    stride: usize,
    xhot: i32,
    yhot: i32,
    bytes: &[u8],
) -> Option<CursorShapeData> {
    if width == 0 || height == 0 || stride < width * 4 {
        return None;
    }
    let needed = (height - 1).checked_mul(stride)?.checked_add(width * 4)?;
    if bytes.len() < needed {
        return None;
    }
    let shape = match format {
        SPA_VIDEO_FORMAT_BGRA => CursorShapeData::from_pixels(width, height, xhot, yhot, |x, y| {
            let off = y * stride + x * 4;
            [bytes[off + 2], bytes[off + 1], bytes[off], bytes[off + 3]]
        }),
        SPA_VIDEO_FORMAT_BGRX => CursorShapeData::from_pixels(width, height, xhot, yhot, |x, y| {
            let off = y * stride + x * 4;
            [bytes[off + 2], bytes[off + 1], bytes[off], 255]
        }),
        SPA_VIDEO_FORMAT_RGBA => CursorShapeData::from_pixels(width, height, xhot, yhot, |x, y| {
            let off = y * stride + x * 4;
            [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]
        }),
        SPA_VIDEO_FORMAT_RGBX => CursorShapeData::from_pixels(width, height, xhot, yhot, |x, y| {
            let off = y * stride + x * 4;
            [bytes[off], bytes[off + 1], bytes[off + 2], 255]
        }),
        SPA_VIDEO_FORMAT_ARGB => CursorShapeData::from_pixels(width, height, xhot, yhot, |x, y| {
            let off = y * stride + x * 4;
            [bytes[off + 1], bytes[off + 2], bytes[off + 3], bytes[off]]
        }),
        SPA_VIDEO_FORMAT_XRGB => CursorShapeData::from_pixels(width, height, xhot, yhot, |x, y| {
            let off = y * stride + x * 4;
            [bytes[off + 1], bytes[off + 2], bytes[off + 3], 255]
        }),
        SPA_VIDEO_FORMAT_ABGR => CursorShapeData::from_pixels(width, height, xhot, yhot, |x, y| {
            let off = y * stride + x * 4;
            [bytes[off + 3], bytes[off + 2], bytes[off + 1], bytes[off]]
        }),
        SPA_VIDEO_FORMAT_XBGR => CursorShapeData::from_pixels(width, height, xhot, yhot, |x, y| {
            let off = y * stride + x * 4;
            [bytes[off + 3], bytes[off + 2], bytes[off + 1], 255]
        }),
        _ => return None,
    };
    Some(shape)
}

unsafe fn parse_spa_meta_cursor(buf: &SpaBuffer, state: &mut PipeWireCursorState) {
    if buf.n_metas == 0 || buf.metas.is_null() {
        return;
    }
    let metas = unsafe { std::slice::from_raw_parts(buf.metas, buf.n_metas as usize) };
    let cursor_hdr_len = std::mem::size_of::<SpaMetaCursor>();
    let bitmap_hdr_len = std::mem::size_of::<SpaMetaBitmap>();
    for meta in metas {
        if meta.meta_type != SPA_META_CURSOR
            || meta.data.is_null()
            || (meta.size as usize) < cursor_hdr_len
        {
            continue;
        }
        let meta_size = meta.size as usize;
        let base = meta.data.cast::<u8>();
        let cursor = unsafe { std::ptr::read_unaligned(base.cast::<SpaMetaCursor>()) };
        if cursor.id == 0 {
            continue;
        }
        if cursor.bitmap_offset != 0 {
            let bmp_off = cursor.bitmap_offset as usize;
            if bmp_off >= cursor_hdr_len && bmp_off.saturating_add(bitmap_hdr_len) <= meta_size {
                let bmp =
                    unsafe { std::ptr::read_unaligned(base.add(bmp_off).cast::<SpaMetaBitmap>()) };
                if bmp.format != 0 {
                    if bmp.offset == 0 || bmp.size.width == 0 || bmp.size.height == 0 {
                        let hidden = CursorShapeData::hidden();
                        if state.shape.as_ref() != Some(&hidden) {
                            state.shape = Some(hidden);
                            state.shape_gen = state.shape_gen.wrapping_add(1);
                        }
                        state.hidden = true;
                    } else if (bmp.offset as usize) >= bitmap_hdr_len && bmp.stride > 0 {
                        let pix_off = bmp_off.saturating_add(bmp.offset as usize);
                        if pix_off < meta_size {
                            let bytes = unsafe {
                                std::slice::from_raw_parts(base.add(pix_off), meta_size - pix_off)
                            };
                            if let Some(shape) = convert_spa_cursor_bitmap(
                                bmp.format,
                                bmp.size.width as usize,
                                bmp.size.height as usize,
                                bmp.stride as usize,
                                cursor.hotspot.x,
                                cursor.hotspot.y,
                                bytes,
                            ) {
                                if std::env::var_os("IROH_VIEW_TRACE").is_some()
                                    && state.shape.as_ref() != Some(&shape)
                                {
                                    eprintln!(
                                        "pw cursor bitmap: fmt={} {}x{} hot=({},{}) pos=({},{})",
                                        bmp.format,
                                        shape.width,
                                        shape.height,
                                        shape.xhot,
                                        shape.yhot,
                                        cursor.position.x,
                                        cursor.position.y,
                                    );
                                }
                                if state.shape.as_ref() != Some(&shape) {
                                    state.shape = Some(shape);
                                    state.shape_gen = state.shape_gen.wrapping_add(1);
                                }
                                state.hidden = false;
                            }
                        }
                    }
                }
            }
        }
        state.pos = Some((cursor.position.x, cursor.position.y));
    }
}

unsafe fn spa_buffer_has_video(buf: &SpaBuffer) -> bool {
    if buf.n_datas == 0 || buf.datas.is_null() {
        return false;
    }
    let first = unsafe { &*buf.datas };
    if first.chunk.is_null() {
        return false;
    }
    let chunk = unsafe { &*first.chunk };
    if (chunk.flags & SPA_CHUNK_FLAG_CORRUPTED) != 0 || chunk.size == 0 {
        return false;
    }
    if first.data_type == SPA_DATA_DMABUF {
        first.fd >= 0
    } else {
        !first.data.is_null()
    }
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    let st = unsafe { &*(data as *const StreamState) };
    if st.stopped.load(Ordering::Relaxed) {
        return;
    }
    let Ok(lib) = pw() else { return };
    // Drain to the newest available PipeWire video buffer to minimize latency, while inspecting
    // SPA_META_Cursor on every dequeued buffer in FIFO order so cursor bitmap changes are never
    // skipped by a subsequent position-only or cursor-only buffer.
    let mut latest_buf: *mut PwBuffer = ptr::null_mut();
    let mut latest_has_video = false;
    loop {
        let b = unsafe { (lib.stream_dequeue_buffer)(st.stream) };
        if b.is_null() {
            break;
        }
        if unsafe { !(*b).buffer.is_null() } {
            let spa_buf = unsafe { &*(*b).buffer };
            if st.want_cursor_meta {
                let mut cursor_guard = st.cursor.lock().unwrap();
                unsafe { parse_spa_meta_cursor(spa_buf, &mut cursor_guard) };
            }
            let has_video = unsafe { spa_buffer_has_video(spa_buf) };
            if has_video {
                if !latest_buf.is_null() {
                    unsafe {
                        (lib.stream_queue_buffer)(st.stream, latest_buf);
                    }
                }
                latest_buf = b;
                latest_has_video = true;
            } else if !latest_has_video {
                if !latest_buf.is_null() {
                    unsafe {
                        (lib.stream_queue_buffer)(st.stream, latest_buf);
                    }
                }
                latest_buf = b;
            } else {
                unsafe {
                    (lib.stream_queue_buffer)(st.stream, b);
                }
            }
        } else {
            unsafe {
                (lib.stream_queue_buffer)(st.stream, b);
            }
        }
    }
    if latest_buf.is_null() {
        return;
    }
    if latest_has_video {
        let fmt = *st.format.lock().unwrap();
        if fmt.width > 0 && fmt.height > 0 {
            let allow_dmabuf = st.allow_dmabuf.load(Ordering::Acquire);
            let captured =
                unsafe { extract_pipewire_frame(&*(*latest_buf).buffer, fmt, allow_dmabuf) };
            match captured {
                Ok(frame) => {
                    *st.latest.lock().unwrap() = Some(frame);
                    st.cond.notify_one();
                }
                Err(e) if std::env::var_os("IROH_VIEW_TRACE").is_some() => {
                    eprintln!("pw extract_pipewire_frame error: {e:#}");
                }
                Err(_) => (),
            }
        }
    }
    unsafe {
        (lib.stream_queue_buffer)(st.stream, latest_buf);
    }
}

fn dmabuf_inode_slot(fd: c_int) -> u64 {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } == 0 && st.st_ino != 0 {
        st.st_ino
    } else {
        0
    }
}

unsafe fn extract_pipewire_frame(
    buf: &SpaBuffer,
    fmt: NegotiatedFormat,
    allow_dmabuf: bool,
) -> Result<CapturedFrame> {
    ensure!(buf.n_datas >= 1 && !buf.datas.is_null(), "empty spa_buffer");
    let datas = unsafe { std::slice::from_raw_parts(buf.datas, buf.n_datas as usize) };
    let first = &datas[0];
    let out_w = (fmt.width & !1).max(2);
    let out_h = (fmt.height & !1).max(2);
    if allow_dmabuf && first.data_type == SPA_DATA_DMABUF && first.fd >= 0 {
        let mut desc: ffi::AVDRMFrameDescriptor = unsafe { std::mem::zeroed() };
        let mut dup_fds: Vec<OwnedFd> = Vec::new();
        let nb_planes = datas.len().min(4);
        for (i, d) in datas.iter().take(nb_planes).enumerate() {
            let dup = unsafe { libc::fcntl(d.fd as c_int, libc::F_DUPFD_CLOEXEC, 0) };
            ensure!(dup >= 0, "dup PipeWire DMA-BUF fd failed");
            let owned = unsafe { OwnedFd::from_raw_fd(dup) };
            let raw_fd = owned.as_raw_fd();
            dup_fds.push(owned);
            let chunk = unsafe { &*d.chunk };
            desc.objects[i] = ffi::AVDRMObjectDescriptor {
                fd: raw_fd,
                size: d.maxsize.max(chunk.size) as usize,
                format_modifier: fmt.modifier,
            };
            desc.layers[0].planes[i] = ffi::AVDRMPlaneDescriptor {
                object_index: i as c_int,
                offset: chunk.offset as isize,
                pitch: chunk.stride as isize,
            };
        }
        desc.nb_objects = nb_planes as c_int;
        desc.nb_layers = 1;
        desc.layers[0].format = fmt.drm_fourcc();
        desc.layers[0].nb_planes = nb_planes as c_int;
        // Use the kernel dma_buf inode so VAAPI surface caching is immune to fd reuse.
        let slot_id = dmabuf_inode_slot(first.fd as c_int);
        let mut lease = Box::new(PwDmaLease {
            descriptor: desc,
            _fds: dup_fds,
        });
        let data_ptr = (&mut lease.descriptor as *mut ffi::AVDRMFrameDescriptor).cast();
        let opaque = Box::into_raw(lease);
        let av_buf = unsafe {
            ffi::av_buffer_create(
                data_ptr,
                std::mem::size_of::<ffi::AVDRMFrameDescriptor>(),
                Some(free_pw_dma_lease),
                opaque.cast(),
                ffi::AV_BUFFER_FLAG_READONLY,
            )
        };
        if av_buf.is_null() {
            unsafe { drop(Box::from_raw(opaque)) };
            bail!("av_buffer_create failed for PipeWire DMA-BUF");
        }
        let mut video = Video::empty();
        video.set_format(Pixel::DRM_PRIME);
        video.set_width(out_w);
        video.set_height(out_h);
        unsafe {
            (*video.as_mut_ptr()).buf[0] = av_buf;
            (*video.as_mut_ptr()).data[0] = data_ptr;
        }
        return Ok(CapturedFrame::Gpu(GpuFrame::dmabuf(video, slot_id, None)));
    }

    ensure!(
        !first.data.is_null() && !first.chunk.is_null(),
        "PipeWire memory buffer not mapped"
    );
    let chunk = unsafe { &*first.chunk };
    let stride = chunk.stride.max((fmt.width * 4) as i32) as usize;
    let src = unsafe {
        std::slice::from_raw_parts(
            (first.data as *const u8).add(chunk.offset as usize),
            (stride * fmt.height as usize).min(first.maxsize as usize),
        )
    };
    let mut video = Video::new(Pixel::BGRA, out_w, out_h);
    let dst_stride = video.stride(0);
    let row_bytes = out_w as usize * 4;
    let swap_rb = matches!(fmt.spa_format, SPA_VIDEO_FORMAT_RGBA | SPA_VIDEO_FORMAT_RGBX);
    for y in 0..out_h as usize {
        if y * stride + row_bytes > src.len() {
            break;
        }
        let srow = &src[y * stride..y * stride + row_bytes];
        let drow = &mut video.data_mut(0)[y * dst_stride..y * dst_stride + row_bytes];
        if swap_rb {
            for (sp, dp) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(4)) {
                dp[0] = sp[2];
                dp[1] = sp[1];
                dp[2] = sp[0];
                dp[3] = 255;
            }
        } else {
            drow.copy_from_slice(srow);
        }
    }
    Ok(CapturedFrame::Cpu(video))
}

// ============================================================================
// KWin Native Screencast & XDG Portal ScreenCast session setup
// ============================================================================

struct KwinStreamHandle {
    conn: WlConn,
    stream_id: u32,
}

impl Drop for KwinStreamHandle {
    fn drop(&mut self) {
        let _ = self
            .conn
            .send(self.stream_id, ZKDE_SCREENCAST_STREAM_CLOSE, &[]);
    }
}

struct PortalSessionHandle {
    conn: Connection,
    session_path: OwnedObjectPath,
}

impl Drop for PortalSessionHandle {
    fn drop(&mut self) {
        if let Ok(proxy) = Proxy::new(
            &self.conn,
            "org.freedesktop.portal.Desktop",
            self.session_path.as_str(),
            "org.freedesktop.portal.Session",
        ) {
            let _: std::result::Result<(), _> = proxy.call("Close", &());
        }
    }
}

enum PipeWireSource {
    Kwin {
        handle: KwinStreamHandle,
        node_id: u32,
        object_serial: Option<u64>,
        cursor_mode: PipeWireCursorMode,
    },
    Portal {
        _session: PortalSessionHandle,
        pw_fd: OwnedFd,
        node_id: u32,
        cursor_mode: PipeWireCursorMode,
    },
}

impl PipeWireSource {
    fn cursor_mode(&self) -> PipeWireCursorMode {
        match self {
            Self::Kwin { cursor_mode, .. } | Self::Portal { cursor_mode, .. } => *cursor_mode,
        }
    }
}

fn negotiate_kwin_screencast(target: &CaptureTarget, cursor_metadata: bool) -> Result<PipeWireSource> {
    let mut conn = connect_wayland_with_kwin_permissions()?;
    let sc_global = conn
        .find_global("zkde_screencast_unstable_v1")
        .cloned()
        .context("KWin zkde_screencast_unstable_v1 not available")?;
    let sc_version = sc_global.version.min(6);
    let sc_id = conn.bind(sc_global.name, &sc_global.interface, sc_version)?;
    let (pointer_mode, cursor_mode) = if cursor_metadata {
        (ZKDE_SCREENCAST_POINTER_METADATA, PipeWireCursorMode::Metadata)
    } else {
        (ZKDE_SCREENCAST_POINTER_EMBEDDED, PipeWireCursorMode::Embedded)
    };

    let stream_id = match target {
        CaptureTarget::KwinOutput { name } => {
            let snap = query_wayland_snapshot(&mut conn)?;
            let output = snap
                .outputs
                .iter()
                .find(|o| o.name == *name)
                .or_else(|| snap.outputs.iter().find(|o| o.primary))
                .or_else(|| snap.outputs.first())
                .with_context(|| format!("Wayland output '{name}' not found"))?;
            let output_global = conn
                .globals
                .iter()
                .find(|g| g.interface == "wl_output" && g.name == output.global_name)
                .cloned()
                .context("wl_output global disappeared")?;
            let wl_output_id =
                conn.bind(output_global.name, &output_global.interface, output_global.version.min(4))?;
            let sid = conn.alloc_id();
            let mut p = WlBuf::new();
            p.u32(sid);
            p.u32(wl_output_id);
            p.u32(pointer_mode);
            conn.send(sc_id, ZKDE_SCREENCAST_STREAM_OUTPUT, &p.bytes)?;
            sid
        }
        CaptureTarget::KwinRegion {
            x,
            y,
            width,
            height,
        } => {
            ensure!(
                sc_version >= 3,
                "KWin screencast version {sc_version} does not support stream_region"
            );
            let sid = conn.alloc_id();
            let mut p = WlBuf::new();
            p.u32(sid);
            p.i32(*x);
            p.i32(*y);
            p.u32(*width);
            p.u32(*height);
            // Scale 0.0 instructs KWin >= v5 to pick the highest scale factor in the region.
            p.fixed(if sc_version >= 5 { 0.0 } else { 1.0 });
            p.u32(pointer_mode);
            conn.send(sc_id, ZKDE_SCREENCAST_STREAM_REGION, &p.bytes)?;
            sid
        }
        CaptureTarget::KwinWindow { uuid } => {
            let sid = conn.alloc_id();
            let mut p = WlBuf::new();
            p.u32(sid);
            p.string(uuid);
            p.u32(pointer_mode);
            conn.send(sc_id, ZKDE_SCREENCAST_STREAM_WINDOW, &p.bytes)?;
            sid
        }
        CaptureTarget::WlrOutput { .. }
        | CaptureTarget::WlrLayout
        | CaptureTarget::Portal { .. } => {
            bail!("unexpected non-KWin target in KWin screencast")
        }
    };

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut node_id: Option<u32> = None;
    let mut object_serial: Option<u64> = None;
    while Instant::now() < deadline {
        let (obj, op, body) = conn.read_event()?;
        if obj == WL_DISPLAY_ID && op == WL_DISPLAY_EVENT_ERROR {
            let mut r = WlReader::new(&body);
            let err_obj = r.u32().unwrap_or(0);
            let code = r.u32().unwrap_or(0);
            let msg = r.string().unwrap_or_default();
            bail!("KWin Wayland protocol error on object {err_obj} ({code}): {msg}");
        }
        if obj != stream_id {
            continue;
        }
        let mut r = WlReader::new(&body);
        match op {
            ZKDE_SCREENCAST_STREAM_EVENT_SERIAL => {
                if let (Some(hi), Some(lo)) = (r.u32(), r.u32()) {
                    object_serial = Some((u64::from(hi) << 32) | u64::from(lo));
                }
            }
            ZKDE_SCREENCAST_STREAM_EVENT_CREATED => {
                node_id = r.u32();
                if node_id.is_some() {
                    break;
                }
            }
            ZKDE_SCREENCAST_STREAM_EVENT_FAILED => {
                let err = r.string().unwrap_or_else(|| "unknown KWin screencast error".into());
                bail!("KWin screencast failed: {err}");
            }
            ZKDE_SCREENCAST_STREAM_EVENT_CLOSED => {
                bail!("KWin screencast stream closed before starting");
            }
            _ => (),
        }
    }
    let node_id = node_id.context("timed out waiting for KWin screencast PipeWire node")?;
    Ok(PipeWireSource::Kwin {
        handle: KwinStreamHandle { conn, stream_id },
        node_id,
        object_serial,
        cursor_mode,
    })
}

fn sanitize_token_key(key: &str) -> String {
    let s: String = key
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
                b as char
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if s.is_empty() { "default".into() } else { s }
}

fn portal_restore_token_path(key: &str) -> Option<PathBuf> {
    let fname = format!("portal-restore-{}", sanitize_token_key(key));
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("iroh-view").join(fname));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".local/state/iroh-view").join(fname))
}

fn load_portal_restore_token(key: &str) -> Option<String> {
    let path = portal_restore_token_path(key)?;
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn save_portal_restore_token(key: &str, token: &str) {
    if token.is_empty() {
        return;
    }
    let Some(path) = portal_restore_token_path(key) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, token);
}

fn clear_portal_restore_token(key: &str) {
    if let Some(path) = portal_restore_token_path(key) {
        let _ = std::fs::remove_file(path);
    }
}

fn portal_request<'a>(
    conn: &Connection,
    proxy: &Proxy<'_>,
    method: &str,
    token: &'a str,
    mut args: HashMap<&str, Value<'a>>,
    session_handle: Option<&OwnedObjectPath>,
) -> Result<HashMap<String, OwnedValue>> {
    let unique = conn
        .unique_name()
        .context("D-Bus unique name missing")?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    let req_path = format!("/org/freedesktop/portal/desktop/request/{unique}/{token}");
    let req_proxy = Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        req_path.as_str(),
        "org.freedesktop.portal.Request",
    )?;
    let mut signals = req_proxy.receive_signal("Response")?;
    args.insert("handle_token", Value::from(token));
    let _handle: OwnedObjectPath = if let Some(sh) = session_handle {
        proxy.call(method, &(sh, args))?
    } else {
        proxy.call(method, &(args,))?
    };
    let msg = signals
        .next()
        .context("ScreenCast portal Response signal closed")?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize()?;
    ensure!(code == 0, "ScreenCast portal {method} declined/failed (code={code})");
    Ok(results)
}

fn select_portal_cursor_mode(avail_cursors: u32, cursor_metadata: bool) -> (Option<u32>, PipeWireCursorMode) {
    if cursor_metadata && (avail_cursors & ZKDE_SCREENCAST_POINTER_METADATA) != 0 {
        (Some(ZKDE_SCREENCAST_POINTER_METADATA), PipeWireCursorMode::Metadata)
    } else if (avail_cursors & ZKDE_SCREENCAST_POINTER_EMBEDDED) != 0 {
        (Some(ZKDE_SCREENCAST_POINTER_EMBEDDED), PipeWireCursorMode::Embedded)
    } else if (avail_cursors & ZKDE_SCREENCAST_POINTER_HIDDEN) != 0 {
        (Some(ZKDE_SCREENCAST_POINTER_HIDDEN), PipeWireCursorMode::Hidden)
    } else {
        (None, PipeWireCursorMode::Hidden)
    }
}

fn negotiate_screencast_portal_once(
    source_kind: &str,
    key: &str,
    use_restore_token: bool,
    attempt: u32,
    cursor_metadata: bool,
) -> Result<PipeWireSource> {
    let conn = Connection::session().context("connect to session D-Bus for Wayland portal")?;
    let proxy = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    )?;
    let avail_types: u32 = proxy.get_property("AvailableSourceTypes").unwrap_or(1);
    let avail_cursors: u32 = proxy.get_property("AvailableCursorModes").unwrap_or(2);
    let portal_version: u32 = proxy.get_property("version").unwrap_or(1);

    let pid = std::process::id();
    let tag = format!("{pid}_{attempt}");
    let mut create_opts = HashMap::new();
    let sess_token = format!("iroh_view_sess_{tag}");
    create_opts.insert("session_handle_token", Value::from(sess_token.as_str()));
    let created = portal_request(
        &conn,
        &proxy,
        "CreateSession",
        &format!("iroh_view_create_{tag}"),
        create_opts,
        None,
    )?;
    let session_str: String = created
        .get("session_handle")
        .context("portal CreateSession missing session_handle")?
        .try_clone()?
        .try_into()?;
    let session_path = OwnedObjectPath::try_from(session_str)?;

    let desired_types = match source_kind {
        "window" if (avail_types & 2) != 0 => 2u32,
        "screen" | "layout" if (avail_types & 1) != 0 => 1u32,
        _ => (avail_types & 3).max(1),
    };
    let saved_token = if use_restore_token && portal_version >= 4 {
        load_portal_restore_token(key)
    } else {
        None
    };
    let mut sel_opts = HashMap::new();
    sel_opts.insert("types", Value::from(desired_types));
    let (portal_cursor_val, cursor_mode) = select_portal_cursor_mode(avail_cursors, cursor_metadata);
    if let Some(mode_val) = portal_cursor_val {
        sel_opts.insert("cursor_mode", Value::from(mode_val));
    }
    if portal_version >= 4 {
        sel_opts.insert("persist_mode", Value::from(2u32));
        if let Some(ref token) = saved_token {
            sel_opts.insert("restore_token", Value::from(token.as_str()));
        }
    }
    portal_request(
        &conn,
        &proxy,
        "SelectSources",
        &format!("iroh_view_select_{tag}"),
        sel_opts,
        Some(&session_path),
    )?;

    let unique = conn
        .unique_name()
        .context("D-Bus unique name missing")?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    let start_token = format!("iroh_view_start_{tag}");
    let req_path = format!("/org/freedesktop/portal/desktop/request/{unique}/{start_token}");
    let req_proxy = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        req_path.as_str(),
        "org.freedesktop.portal.Request",
    )?;
    let mut signals = req_proxy.receive_signal("Response")?;
    let mut start_opts = HashMap::new();
    start_opts.insert("handle_token", Value::from(start_token.as_str()));
    let _req: OwnedObjectPath = proxy.call("Start", &(&session_path, "", start_opts))?;
    let msg = signals
        .next()
        .context("ScreenCast portal Start Response closed")?;
    let (code, started): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize()?;
    ensure!(code == 0, "ScreenCast portal Start declined/failed (code={code})");
    if let Some(val) = started.get("restore_token")
        && let Ok(token) = val.try_clone().and_then(String::try_from)
    {
        save_portal_restore_token(key, &token);
    }
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> = started
        .get("streams")
        .context("portal Start returned no streams")?
        .try_clone()?
        .try_into()?;
    let node_id = streams
        .first()
        .map(|(id, _)| *id)
        .context("portal Start returned empty stream list")?;

    let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
    let fd: zbus::zvariant::OwnedFd = proxy.call("OpenPipeWireRemote", &(&session_path, empty_opts))?;
    Ok(PipeWireSource::Portal {
        _session: PortalSessionHandle { conn, session_path },
        pw_fd: OwnedFd::from(fd),
        node_id,
        cursor_mode,
    })
}

fn negotiate_screencast_portal(
    source_kind: &str,
    key: &str,
    cursor_metadata: bool,
) -> Result<PipeWireSource> {
    let had_token = load_portal_restore_token(key).is_some();
    match negotiate_screencast_portal_once(source_kind, key, true, 1, cursor_metadata) {
        Ok(src) => Ok(src),
        Err(first_err) if had_token => {
            eprintln!(
                "Portal restore token failed ({first_err:#}); clearing cached token and retrying"
            );
            clear_portal_restore_token(key);
            negotiate_screencast_portal_once(source_kind, key, false, 2, cursor_metadata)
        }
        Err(err) => Err(err),
    }
}

enum CachedFrame {
    Cpu(Video),
    Gpu { frame: Video, slot_id: u64 },
}

impl CachedFrame {
    fn clone_frame(&self) -> Result<CapturedFrame> {
        let mut clone = Video::empty();
        match self {
            Self::Cpu(v) => {
                unsafe {
                    ensure!(
                        ffi::av_frame_ref(clone.as_mut_ptr(), v.as_ptr()) >= 0,
                        "ref cached PipeWire CPU frame failed"
                    );
                }
                Ok(CapturedFrame::Cpu(clone))
            }
            Self::Gpu { frame, slot_id } => {
                unsafe {
                    ensure!(
                        ffi::av_frame_ref(clone.as_mut_ptr(), frame.as_ptr()) >= 0,
                        "ref cached PipeWire GPU frame failed"
                    );
                }
                Ok(CapturedFrame::Gpu(GpuFrame::dmabuf(clone, *slot_id, None)))
            }
        }
    }
}

/// Zero-copy Wayland ScreenCast (KWin native or XDG Portal) + PipeWire DMA-BUF capture (with
/// automatic MemFd/MemPtr fallback and damage-driven idle skipping).
pub struct PipeWireCapture {
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    stream: *mut c_void,
    _hook: Box<SpaHook>,
    _events: Box<PwStreamEvents>,
    kwin_handle: Option<KwinStreamHandle>,
    portal_session: Option<PortalSessionHandle>,
    state: Arc<StreamState>,
    last_frame: Option<CachedFrame>,
    fps: u32,
    dma_active: bool,
    is_kwin: bool,
    cursor_mode: PipeWireCursorMode,
    cursor_capable: bool,
    last_cursor_shape_gen: u64,
    last_cursor_pos: Option<(i32, i32, bool)>,
    embedded_cursor_suppressed: bool,
}

unsafe impl Send for PipeWireCapture {}

impl PipeWireCapture {
    pub fn open(fps: u32, cursor_metadata: bool) -> Result<Self> {
        // Auto-prefer KWin native screencast if available, otherwise XDG Portal.
        if let Ok(display) = WaylandDisplay::open()
            && display.has_kwin_screencast()
            && let Ok(sources) = display.select(&Selection::Layout)
            && let Some(first) = sources.first()
        {
            let target = display.capture_target_for(first, true);
            return Self::open_target(target, fps, true, cursor_metadata);
        }
        Self::open_target(
            CaptureTarget::Portal {
                source_kind: "layout".into(),
                key: "layout".into(),
            },
            fps,
            true,
            cursor_metadata,
        )
    }

    pub fn open_target(
        target: CaptureTarget,
        fps: u32,
        allow_dmabuf: bool,
        cursor_metadata: bool,
    ) -> Result<Self> {
        let lib = pw()?;
        let source = match target {
            CaptureTarget::Portal { source_kind, key } => {
                negotiate_screencast_portal(&source_kind, &key, cursor_metadata)?
            }
            CaptureTarget::WlrOutput { name } => {
                negotiate_screencast_portal("screen", &format!("screen-{name}"), cursor_metadata)?
            }
            CaptureTarget::WlrLayout => {
                negotiate_screencast_portal("layout", "layout", cursor_metadata)?
            }
            other => match negotiate_kwin_screencast(&other, cursor_metadata) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!(
                        "KWin screencast unavailable ({e:#}); falling back to XDG ScreenCast portal"
                    );
                    negotiate_screencast_portal("layout", "layout", cursor_metadata)?
                }
            },
        };
        let is_kwin = matches!(source, PipeWireSource::Kwin { .. });
        let cursor_mode = source.cursor_mode();
        let want_cursor_meta = cursor_mode == PipeWireCursorMode::Metadata;

        let state = Arc::new(StreamState {
            stream: ptr::null_mut(),
            fps,
            allow_dmabuf: AtomicBool::new(allow_dmabuf),
            want_cursor_meta,
            format: Mutex::new(NegotiatedFormat::default()),
            latest: Mutex::new(None),
            cursor: Mutex::new(PipeWireCursorState::default()),
            cond: Condvar::new(),
            error: Mutex::new(None),
            stopped: AtomicBool::new(false),
        });

        unsafe {
            let name = CString::new("iroh-view-pw")?;
            let thread_loop = (lib.thread_loop_new)(name.as_ptr(), ptr::null());
            ensure!(!thread_loop.is_null(), "pw_thread_loop_new failed");
            (lib.thread_loop_lock)(thread_loop);
            let main_loop = (lib.thread_loop_get_loop)(thread_loop);
            let context = (lib.context_new)(main_loop, ptr::null_mut(), 0);
            if context.is_null() {
                (lib.thread_loop_unlock)(thread_loop);
                (lib.thread_loop_destroy)(thread_loop);
                bail!("pw_context_new failed");
            }

            let (core, kwin_handle, portal_session, target_id, target_serial) = match source {
                PipeWireSource::Kwin {
                    handle,
                    node_id,
                    object_serial,
                    ..
                } => {
                    let core = (lib.context_connect)(context, ptr::null_mut(), 0);
                    if core.is_null() {
                        (lib.context_destroy)(context);
                        (lib.thread_loop_unlock)(thread_loop);
                        (lib.thread_loop_destroy)(thread_loop);
                        bail!("pw_context_connect failed");
                    }
                    (core, Some(handle), None, node_id, object_serial)
                }
                PipeWireSource::Portal {
                    _session,
                    pw_fd,
                    node_id,
                    ..
                } => {
                    let raw_fd = pw_fd.into_raw_fd();
                    let core = (lib.context_connect_fd)(context, raw_fd, ptr::null_mut(), 0);
                    if core.is_null() {
                        libc::close(raw_fd);
                        (lib.context_destroy)(context);
                        (lib.thread_loop_unlock)(thread_loop);
                        (lib.thread_loop_destroy)(thread_loop);
                        bail!("pw_context_connect_fd failed");
                    }
                    (core, None, Some(_session), node_id, None)
                }
            };

            let props = (lib.properties_new)(
                c"media.type".as_ptr(),
                c"Video".as_ptr(),
                c"media.category".as_ptr(),
                c"Capture".as_ptr(),
                c"media.role".as_ptr(),
                c"Screen".as_ptr(),
                ptr::null::<c_char>(),
            );
            let connect_target_id = if let Some(serial) = target_serial {
                let serial_c = CString::new(serial.to_string())?;
                (lib.properties_set)(props, c"target.object".as_ptr(), serial_c.as_ptr());
                PW_ID_ANY
            } else {
                target_id
            };
            let stream = (lib.stream_new)(core, c"iroh-view".as_ptr(), props);
            if stream.is_null() {
                (lib.core_disconnect)(core);
                (lib.context_destroy)(context);
                (lib.thread_loop_unlock)(thread_loop);
                (lib.thread_loop_destroy)(thread_loop);
                bail!("pw_stream_new failed");
            }
            // SAFETY: stream pointer is written once before listener callbacks can fire.
            let state_mut = Arc::as_ptr(&state) as *mut StreamState;
            (*state_mut).stream = stream;

            let mut hook = Box::new(std::mem::zeroed::<SpaHook>());
            let events = Box::new(PwStreamEvents {
                version: PW_VERSION_STREAM_EVENTS,
                _pad: 0,
                destroy: None,
                state_changed: Some(on_state_changed),
                control_info: None,
                io_changed: None,
                param_changed: Some(on_param_changed),
                add_buffer: None,
                remove_buffer: None,
                process: Some(on_process),
                drained: None,
                command: None,
                trigger_done: None,
            });
            (lib.stream_add_listener)(
                stream,
                &mut *hook,
                &*events,
                Arc::as_ptr(&state) as *mut c_void,
            );
            let pod_dma = build_enum_format_pod(fps, true);
            let pod_mem = build_enum_format_pod(fps, false);
            let mut params_both = [pod_dma.as_ptr(), pod_mem.as_ptr()];
            let mut params_mem = [pod_mem.as_ptr()];
            let (params_ptr, params_len) = if allow_dmabuf {
                (params_both.as_mut_ptr(), params_both.len() as c_uint)
            } else {
                (params_mem.as_mut_ptr(), params_mem.len() as c_uint)
            };
            let rc = (lib.stream_connect)(
                stream,
                PW_DIRECTION_INPUT,
                connect_target_id,
                PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
                params_ptr,
                params_len,
            );
            if rc != 0 {
                (lib.stream_destroy)(stream);
                (lib.core_disconnect)(core);
                (lib.context_destroy)(context);
                (lib.thread_loop_unlock)(thread_loop);
                (lib.thread_loop_destroy)(thread_loop);
                bail!("pw_stream_connect failed: {rc}");
            }
            (lib.thread_loop_unlock)(thread_loop);
            if (lib.thread_loop_start)(thread_loop) != 0 {
                (lib.stream_destroy)(stream);
                (lib.core_disconnect)(core);
                (lib.context_destroy)(context);
                (lib.thread_loop_destroy)(thread_loop);
                bail!("pw_thread_loop_start failed");
            }

            let mut capture = Self {
                thread_loop,
                context,
                core,
                stream,
                _hook: hook,
                _events: events,
                kwin_handle,
                portal_session,
                state,
                last_frame: None,
                fps,
                dma_active: allow_dmabuf,
                is_kwin,
                cursor_mode,
                cursor_capable: cursor_metadata,
                last_cursor_shape_gen: 0,
                last_cursor_pos: None,
                embedded_cursor_suppressed: false,
            };

            // Wait briefly for initial PipeWire format negotiation + first frame so callers
            // know the exact negotiated resolution before initializing the video encoder.
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut guard = capture.state.latest.lock().unwrap();
            while guard.is_none() {
                if let Some(err) = capture.state.error.lock().unwrap().clone() {
                    drop(guard);
                    bail!("{err}");
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (g, _) = capture.state.cond.wait_timeout(guard, remaining).unwrap();
                guard = g;
            }
            if let Some(frame) = guard.as_ref() {
                capture.dma_active = matches!(frame, CapturedFrame::Gpu(_));
            }
            drop(guard);

            Ok(capture)
        }
    }

    pub fn dimensions(&self) -> Option<(u32, u32)> {
        let fmt = *self.state.format.lock().unwrap();
        (fmt.width >= 2 && fmt.height >= 2).then_some((fmt.width & !1, fmt.height & !1))
    }

    pub fn name(&self) -> &'static str {
        match (self.is_kwin, self.dma_active) {
            (true, true) => "KWin PipeWire DMA-BUF",
            (true, false) => "KWin PipeWire MemFd",
            (false, true) => "Wayland PipeWire DMA-BUF",
            (false, false) => "Wayland PipeWire MemFd",
        }
    }

    fn poll_kwin_events(&mut self) -> Result<()> {
        let Some(handle) = &mut self.kwin_handle else {
            return Ok(());
        };
        while let Some((obj, op, _body)) = handle.conn.try_read_event()? {
            if obj == handle.stream_id && op == ZKDE_SCREENCAST_STREAM_EVENT_CLOSED {
                bail!("KWin screencast stream was closed by compositor");
            }
        }
        Ok(())
    }

    pub fn take_damage(&mut self) -> Option<bool> {
        if self.last_frame.is_none() {
            return Some(true);
        }
        Some(self.state.latest.lock().unwrap().is_some())
    }

    pub fn reset_cursor(&mut self) {
        self.last_cursor_shape_gen = 0;
        self.last_cursor_pos = None;
        self.embedded_cursor_suppressed = false;
    }

    pub fn current_cursor_shape(&self) -> Option<CursorShapeData> {
        if !self.cursor_capable {
            return None;
        }
        match self.cursor_mode {
            PipeWireCursorMode::Metadata => self.state.cursor.lock().unwrap().shape.clone(),
            PipeWireCursorMode::Embedded => Some(CursorShapeData::hidden()),
            PipeWireCursorMode::Hidden => None,
        }
    }

    pub fn poll_cursor(&mut self, source: &Source) -> Option<CursorPoll> {
        if !self.cursor_capable {
            return None;
        }
        match self.cursor_mode {
            PipeWireCursorMode::Metadata => {
                let guard = self.state.cursor.lock().unwrap();
                let shape = if guard.shape_gen != self.last_cursor_shape_gen {
                    self.last_cursor_shape_gen = guard.shape_gen;
                    guard.shape.clone()
                } else {
                    None
                };
                let pos = if let Some((px, py)) = guard.pos {
                    let cx = source.x.saturating_add(px);
                    let cy = source.y.saturating_add(py);
                    let visible = !guard.hidden
                        && px >= 0
                        && py >= 0
                        && px < source.width as i32
                        && py < source.height as i32;
                    let next_pos = (cx, cy, visible);
                    if self.last_cursor_pos != Some(next_pos) || shape.is_some() {
                        self.last_cursor_pos = Some(next_pos);
                        Some(next_pos)
                    } else {
                        None
                    }
                } else {
                    None
                };
                if shape.is_some() || pos.is_some() {
                    Some(CursorPoll { shape, pos })
                } else {
                    None
                }
            }
            PipeWireCursorMode::Embedded => {
                // Fallback for portals that only support embedded cursors: send a 1x1 transparent
                // native cursor so the viewer hides its local OS cursor while hovering and avoids
                // rendering a duplicate cursor on top of the embedded stream cursor.
                if !self.embedded_cursor_suppressed {
                    self.embedded_cursor_suppressed = true;
                    Some(CursorPoll {
                        shape: Some(CursorShapeData::hidden()),
                        pos: Some((source.x, source.y, false)),
                    })
                } else {
                    None
                }
            }
            PipeWireCursorMode::Hidden => None,
        }
    }

    pub fn disable_gpu(&mut self, error: &anyhow::Error) {
        if !self.state.allow_dmabuf.swap(false, Ordering::AcqRel) {
            return;
        }
        eprintln!("PipeWire DMA-BUF import failed ({error:#}); switching to PipeWire MemFd/SHM");
        self.dma_active = false;
        self.last_frame = None;
        *self.state.latest.lock().unwrap() = None;
        if let Ok(lib) = pw() {
            let pod_mem = build_enum_format_pod(self.fps, false);
            let mut ptrs = [pod_mem.as_ptr()];
            unsafe {
                (lib.thread_loop_lock)(self.thread_loop);
                let _ = (lib.stream_update_params)(self.stream, ptrs.as_mut_ptr(), 1);
                (lib.thread_loop_unlock)(self.thread_loop);
            }
            // Wait up to 1s for PipeWire to deliver a CPU frame on the renegotiated stream.
            let deadline = Instant::now() + Duration::from_secs(1);
            let mut guard = self.state.latest.lock().unwrap();
            while guard.is_none() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (g, _) = self.state.cond.wait_timeout(guard, remaining).unwrap();
                guard = g;
            }
        }
    }

    pub fn frame(&mut self) -> Result<CapturedFrame> {
        self.poll_kwin_events()?;
        if let Some(err) = self.state.error.lock().unwrap().clone() {
            bail!("{err}");
        }
        let mut guard = self.state.latest.lock().unwrap();
        if guard.is_none() && self.last_frame.is_none() {
            let (g, _) = self
                .state
                .cond
                .wait_timeout(guard, Duration::from_millis(200))
                .unwrap();
            guard = g;
        }
        if let Some(frame) = guard.take() {
            match &frame {
                CapturedFrame::Gpu(gpu) => {
                    if let crate::capture_gpu::GpuFrameData::DrmPrime(ref frame) = gpu.data {
                        self.dma_active = true;
                        let mut clone = Video::empty();
                        unsafe {
                            if ffi::av_frame_ref(clone.as_mut_ptr(), frame.as_ptr()) >= 0 {
                                self.last_frame = Some(CachedFrame::Gpu {
                                    frame: clone,
                                    slot_id: gpu.slot_id,
                                });
                            }
                        }
                    }
                }
                CapturedFrame::Cpu(v) => {
                    self.dma_active = false;
                    let mut clone = Video::empty();
                    unsafe {
                        if ffi::av_frame_ref(clone.as_mut_ptr(), v.as_ptr()) >= 0 {
                            self.last_frame = Some(CachedFrame::Cpu(clone));
                        }
                    }
                }
            }
            return Ok(frame);
        }
        if let Some(prev) = &self.last_frame {
            return prev.clone_frame();
        }
        bail!("waiting for first Wayland PipeWire frame")
    }
}

impl Drop for PipeWireCapture {
    fn drop(&mut self) {
        self.state.stopped.store(true, Ordering::Release);
        if let Ok(lib) = pw() {
            unsafe {
                (lib.thread_loop_stop)(self.thread_loop);
                (lib.stream_destroy)(self.stream);
                (lib.core_disconnect)(self.core);
                (lib.context_destroy)(self.context);
                (lib.thread_loop_destroy)(self.thread_loop);
            }
        }
        // Drop KWin screencast handle and portal session after PipeWire stream teardown.
        drop(self.kwin_handle.take());
        drop(self.portal_session.take());
    }
}

// ============================================================================
// Zero-prompt wlroots Screencopy Capture (Sway, Hyprland, River, LabWC, Wayfire)
// ============================================================================

struct WlrShmBuffer {
    pool_id: u32,
    buffer_id: u32,
    _fd: OwnedFd,
    ptr: *mut u8,
    size: usize,
    width: u32,
    height: u32,
    stride: u32,
    format: u32,
}

unsafe impl Send for WlrShmBuffer {}

impl Drop for WlrShmBuffer {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.size > 0 {
            unsafe {
                libc::munmap(self.ptr.cast(), self.size);
            }
        }
    }
}

struct WlrOutputCapture {
    wl_output_id: u32,
    offset_x: u32,
    offset_y: u32,
    shm: Option<WlrShmBuffer>,
    pending_frame: Option<u32>,
    pending_flags: u32,
    has_copied_once: bool,
}

/// Native Wayland `zwlr_screencopy_manager_v1` SHM capture with `copy_with_damage`
/// (works headlessly over SSH with zero portal prompt on Sway, Hyprland, River, LabWC, Wayfire).
pub struct WlrScreencopyCapture {
    conn: WlConn,
    shm_id: u32,
    mgr_id: u32,
    mgr_version: u32,
    outputs: Vec<WlrOutputCapture>,
    width: u32,
    height: u32,
    canvas: Video,
    damaged: bool,
    cursor_capable: bool,
    embedded_cursor_suppressed: bool,
}

unsafe impl Send for WlrScreencopyCapture {}

impl WlrScreencopyCapture {
    pub fn open_output(output_name: Option<&str>, cursor_capable: bool) -> Result<Self> {
        let mut conn = WlConn::connect()?;
        let shm_g = conn
            .find_global("wl_shm")
            .cloned()
            .context("compositor missing wl_shm")?;
        let mgr_g = conn
            .find_global("zwlr_screencopy_manager_v1")
            .cloned()
            .context("compositor missing zwlr_screencopy_manager_v1")?;
        let snap = query_wayland_snapshot(&mut conn)?;
        ensure!(!snap.outputs.is_empty(), "no Wayland outputs found");

        let selected: Vec<WaylandOutput> = if let Some(name) = output_name {
            let found = snap
                .outputs
                .iter()
                .find(|o| o.name == name)
                .or_else(|| snap.outputs.iter().find(|o| o.primary))
                .or_else(|| snap.outputs.first())
                .cloned()
                .context("Wayland output not found")?;
            vec![found]
        } else {
            snap.outputs.clone()
        };

        let shm_id = conn.bind(shm_g.name, &shm_g.interface, shm_g.version.min(1))?;
        let mgr_version = mgr_g.version.min(3);
        let mgr_id = conn.bind(mgr_g.name, &mgr_g.interface, mgr_version)?;

        let min_lx = selected.iter().map(|o| o.logical_x).min().unwrap_or(0);
        let min_ly = selected.iter().map(|o| o.logical_y).min().unwrap_or(0);
        let max_scale = selected
            .iter()
            .map(|o| o.scale_x().max(o.scale_y()))
            .fold(1.0f64, f64::max);

        let mut outputs = Vec::with_capacity(selected.len());
        let mut canvas_w = 0u32;
        let mut canvas_h = 0u32;
        for out in &selected {
            let g = conn
                .globals
                .iter()
                .find(|g| g.interface == "wl_output" && g.name == out.global_name)
                .cloned()
                .context("wl_output global disappeared")?;
            let wl_output_id = conn.bind(g.name, &g.interface, g.version.min(4))?;
            let (ox, oy) = if selected.len() == 1 {
                (0, 0)
            } else {
                (
                    ((f64::from(out.logical_x - min_lx) * max_scale).round().max(0.0)) as u32,
                    ((f64::from(out.logical_y - min_ly) * max_scale).round().max(0.0)) as u32,
                )
            };
            canvas_w = canvas_w.max(ox + out.physical_width);
            canvas_h = canvas_h.max(oy + out.physical_height);
            outputs.push(WlrOutputCapture {
                wl_output_id,
                offset_x: ox,
                offset_y: oy,
                shm: None,
                pending_frame: None,
                pending_flags: 0,
                has_copied_once: false,
            });
        }
        let width = (canvas_w & !1).max(2);
        let height = (canvas_h & !1).max(2);
        let canvas = Video::new(Pixel::BGRA, width, height);

        let mut cap = Self {
            conn,
            shm_id,
            mgr_id,
            mgr_version,
            outputs,
            width,
            height,
            canvas,
            damaged: true,
            cursor_capable,
            embedded_cursor_suppressed: false,
        };
        // Perform one synchronous capture immediately so dimensions match actual compositor buffers.
        cap.capture_all_blocking()?;
        Ok(cap)
    }

    fn ensure_shm(
        conn: &mut WlConn,
        shm_id: u32,
        slot: &mut Option<WlrShmBuffer>,
        format: u32,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<()> {
        if let Some(buf) = slot.as_ref()
            && buf.format == format
            && buf.width == width
            && buf.height == height
            && buf.stride == stride
        {
            return Ok(());
        }
        if let Some(old) = slot.take() {
            let _ = conn.send(old.buffer_id, WL_BUFFER_DESTROY, &[]);
            let _ = conn.send(old.pool_id, WL_SHM_POOL_DESTROY, &[]);
        }
        let size = (stride as usize)
            .checked_mul(height as usize)
            .context("screencopy buffer size overflow")?;
        ensure!(size > 0 && size <= 256 * 1024 * 1024, "invalid screencopy size");
        let fd = create_memfd(c"iroh-view-sc", size)?;
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        ensure!(ptr != libc::MAP_FAILED, "mmap screencopy shm failed");
        let pool_id = conn.alloc_id();
        let mut pp = WlBuf::new();
        pp.u32(pool_id);
        pp.i32(size as i32);
        conn.send_with_fd(shm_id, WL_SHM_CREATE_POOL, &pp.bytes, fd.as_raw_fd())?;

        let buffer_id = conn.alloc_id();
        let mut bp = WlBuf::new();
        bp.u32(buffer_id);
        bp.i32(0); // offset
        bp.i32(width as i32);
        bp.i32(height as i32);
        bp.i32(stride as i32);
        bp.u32(format);
        conn.send(pool_id, WL_SHM_POOL_CREATE_BUFFER, &bp.bytes)?;

        *slot = Some(WlrShmBuffer {
            pool_id,
            buffer_id,
            _fd: fd,
            ptr: ptr.cast(),
            size,
            width,
            height,
            stride,
            format,
        });
        Ok(())
    }

    fn blit_output(&mut self, idx: usize) {
        let out = &self.outputs[idx];
        let Some(shm) = out.shm.as_ref() else { return };
        let y_invert = (out.pending_flags & WLR_SCREENCOPY_FLAG_Y_INVERT) != 0;
        let swap_rb = matches!(
            shm.format,
            WL_SHM_FORMAT_ABGR8888 | WL_SHM_FORMAT_XBGR8888
        );
        let src = unsafe { std::slice::from_raw_parts(shm.ptr, shm.size) };
        let dst_stride = self.canvas.stride(0);
        let dst = self.canvas.data_mut(0);
        let copy_w = shm.width.min(self.width.saturating_sub(out.offset_x)) as usize;
        let copy_h = shm.height.min(self.height.saturating_sub(out.offset_y)) as usize;
        let row_bytes = copy_w * 4;
        for y in 0..copy_h {
            let sy = if y_invert {
                shm.height as usize - 1 - y
            } else {
                y
            };
            let s_off = sy * shm.stride as usize;
            let d_off = (out.offset_y as usize + y) * dst_stride + out.offset_x as usize * 4;
            if s_off + row_bytes > src.len() || d_off + row_bytes > dst.len() {
                continue;
            }
            let srow = &src[s_off..s_off + row_bytes];
            let drow = &mut dst[d_off..d_off + row_bytes];
            if swap_rb {
                for (sp, dp) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(4)) {
                    dp[0] = sp[2];
                    dp[1] = sp[1];
                    dp[2] = sp[0];
                    dp[3] = 255;
                }
            } else {
                drow.copy_from_slice(srow);
            }
        }
    }

    fn start_capture_for(&mut self, idx: usize, with_damage: bool) -> Result<()> {
        let wl_output_id = self.outputs[idx].wl_output_id;
        let fid = self.conn.alloc_id();
        let mut p = WlBuf::new();
        p.u32(fid);
        p.i32(1); // overlay_cursor = 1
        p.u32(wl_output_id);
        self.conn
            .send(self.mgr_id, WLR_SCREENCOPY_MGR_CAPTURE_OUTPUT, &p.bytes)?;

        // Wait for buffer info (+ buffer_done on v3).
        let mut chosen: Option<(u32, u32, u32, u32)> = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let (obj, op, body) = self.conn.read_event()?;
            if obj == WL_DISPLAY_ID && op == WL_DISPLAY_EVENT_ERROR {
                let mut r = WlReader::new(&body);
                let err_obj = r.u32().unwrap_or(0);
                let code = r.u32().unwrap_or(0);
                let msg = r.string().unwrap_or_default();
                bail!("wlr-screencopy protocol error on {err_obj} ({code}): {msg}");
            }
            if obj != fid {
                continue;
            }
            let mut r = WlReader::new(&body);
            match op {
                WLR_SCREENCOPY_EVENT_BUFFER => {
                    if let (Some(fmt), Some(w), Some(h), Some(stride)) =
                        (r.u32(), r.u32(), r.u32(), r.u32())
                    {
                        let supported = matches!(
                            fmt,
                            WL_SHM_FORMAT_ARGB8888
                                | WL_SHM_FORMAT_XRGB8888
                                | WL_SHM_FORMAT_ABGR8888
                                | WL_SHM_FORMAT_XBGR8888
                        );
                        if supported || chosen.is_none() {
                            chosen = Some((fmt, w, h, stride));
                        }
                        if self.mgr_version < 3 {
                            break;
                        }
                    }
                }
                WLR_SCREENCOPY_EVENT_BUFFER_DONE => break,
                WLR_SCREENCOPY_EVENT_FAILED => {
                    let _ = self.conn.send(fid, WLR_SCREENCOPY_FRAME_DESTROY, &[]);
                    bail!("wlr-screencopy frame failed");
                }
                _ => (),
            }
        }
        let (fmt, w, h, stride) =
            chosen.context("timed out waiting for wlr-screencopy buffer parameters")?;
        // Adjust single-output canvas dimensions if compositor buffer size differs from wl_output mode.
        if self.outputs.len() == 1 {
            let ew = (w & !1).max(2);
            let eh = (h & !1).max(2);
            if ew != self.width || eh != self.height {
                self.width = ew;
                self.height = eh;
                self.canvas = Video::new(Pixel::BGRA, ew, eh);
            }
        }
        Self::ensure_shm(
            &mut self.conn,
            self.shm_id,
            &mut self.outputs[idx].shm,
            fmt,
            w,
            h,
            stride,
        )?;
        let buf_id = self.outputs[idx].shm.as_ref().unwrap().buffer_id;
        let mut cp = WlBuf::new();
        cp.u32(buf_id);
        let opcode = if with_damage && self.mgr_version >= 2 && self.outputs[idx].has_copied_once {
            WLR_SCREENCOPY_FRAME_COPY_WITH_DAMAGE
        } else {
            WLR_SCREENCOPY_FRAME_COPY
        };
        self.conn.send(fid, opcode, &cp.bytes)?;
        self.outputs[idx].pending_frame = Some(fid);
        self.outputs[idx].pending_flags = 0;
        Ok(())
    }

    fn capture_all_blocking(&mut self) -> Result<()> {
        for i in 0..self.outputs.len() {
            self.start_capture_for(i, false)?;
            let fid = self.outputs[i].pending_frame.unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let (obj, op, body) = self.conn.read_event()?;
                if obj != fid {
                    continue;
                }
                match op {
                    WLR_SCREENCOPY_EVENT_FLAGS => {
                        let mut r = WlReader::new(&body);
                        self.outputs[i].pending_flags = r.u32().unwrap_or(0);
                    }
                    WLR_SCREENCOPY_EVENT_READY => {
                        let _ = self.conn.send(fid, WLR_SCREENCOPY_FRAME_DESTROY, &[]);
                        self.outputs[i].pending_frame = None;
                        self.outputs[i].has_copied_once = true;
                        self.blit_output(i);
                        self.damaged = true;
                        break;
                    }
                    WLR_SCREENCOPY_EVENT_FAILED => {
                        let _ = self.conn.send(fid, WLR_SCREENCOPY_FRAME_DESTROY, &[]);
                        self.outputs[i].pending_frame = None;
                        bail!("wlr-screencopy capture failed");
                    }
                    _ => (),
                }
            }
            ensure!(
                self.outputs[i].pending_frame.is_none(),
                "timed out waiting for wlr-screencopy frame ready"
            );
        }
        // Pre-arm copy_with_damage on single-output captures for zero-polling damage detection.
        if self.outputs.len() == 1 && self.mgr_version >= 2 {
            let _ = self.start_capture_for(0, true);
        }
        Ok(())
    }

    fn poll_pending_damage(&mut self, timeout_ms: i32) -> Result<bool> {
        if self.outputs.len() != 1 {
            return Ok(true);
        }
        let Some(fid) = self.outputs[0].pending_frame else {
            return Ok(true);
        };
        if timeout_ms > 0 && !self.conn.wait_readable(timeout_ms)? {
            return Ok(false);
        }
        while let Some((obj, op, body)) = self.conn.try_read_event()? {
            if obj == WL_DISPLAY_ID && op == WL_DISPLAY_EVENT_ERROR {
                let mut r = WlReader::new(&body);
                let err_obj = r.u32().unwrap_or(0);
                let code = r.u32().unwrap_or(0);
                let msg = r.string().unwrap_or_default();
                bail!("wlr-screencopy error on {err_obj} ({code}): {msg}");
            }
            if obj != fid {
                continue;
            }
            match op {
                WLR_SCREENCOPY_EVENT_FLAGS => {
                    let mut r = WlReader::new(&body);
                    self.outputs[0].pending_flags = r.u32().unwrap_or(0);
                }
                WLR_SCREENCOPY_EVENT_READY => {
                    let _ = self.conn.send(fid, WLR_SCREENCOPY_FRAME_DESTROY, &[]);
                    self.outputs[0].pending_frame = None;
                    self.outputs[0].has_copied_once = true;
                    self.blit_output(0);
                    self.damaged = true;
                    let _ = self.start_capture_for(0, true);
                    return Ok(true);
                }
                WLR_SCREENCOPY_EVENT_FAILED => {
                    let _ = self.conn.send(fid, WLR_SCREENCOPY_FRAME_DESTROY, &[]);
                    self.outputs[0].pending_frame = None;
                    bail!("wlr-screencopy frame failed");
                }
                _ => (),
            }
        }
        Ok(false)
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn name(&self) -> &'static str {
        "Wayland wlr-screencopy"
    }

    pub fn take_damage(&mut self) -> Option<bool> {
        if self.damaged {
            self.damaged = false;
            return Some(true);
        }
        if self.outputs.len() == 1 && self.outputs[0].pending_frame.is_some() {
            if self.poll_pending_damage(0).unwrap_or(false) {
                self.damaged = false;
                return Some(true);
            }
            return Some(false);
        }
        Some(true)
    }

    pub fn reset_cursor(&mut self) {
        self.embedded_cursor_suppressed = false;
    }

    pub fn current_cursor_shape(&self) -> Option<CursorShapeData> {
        self.cursor_capable.then(CursorShapeData::hidden)
    }

    pub fn poll_cursor(&mut self, source: &Source) -> Option<CursorPoll> {
        // wlr-screencopy has no separate cursor metadata channel; the compositor overlays the
        // remote cursor into the SHM frame. Send a 1x1 transparent native cursor once so the
        // viewer hides its local OS cursor while hovering and avoids a duplicate cursor.
        if self.cursor_capable && !self.embedded_cursor_suppressed {
            self.embedded_cursor_suppressed = true;
            Some(CursorPoll {
                shape: Some(CursorShapeData::hidden()),
                pos: Some((source.x, source.y, false)),
            })
        } else {
            None
        }
    }

    pub fn frame(&mut self) -> Result<CapturedFrame> {
        if self.outputs.len() == 1 {
            if self.outputs[0].pending_frame.is_some() {
                let _ = self.poll_pending_damage(16)?;
            } else {
                self.capture_all_blocking()?;
            }
        } else {
            self.capture_all_blocking()?;
        }
        self.damaged = false;
        let mut out = Video::new(Pixel::BGRA, self.width, self.height);
        let dst_stride = out.stride(0);
        let src_stride = self.canvas.stride(0);
        let row_bytes = self.width as usize * 4;
        for y in 0..self.height as usize {
            let s = &self.canvas.data(0)[y * src_stride..y * src_stride + row_bytes];
            let d = &mut out.data_mut(0)[y * dst_stride..y * dst_stride + row_bytes];
            d.copy_from_slice(s);
        }
        Ok(CapturedFrame::Cpu(out))
    }
}

impl Drop for WlrScreencopyCapture {
    fn drop(&mut self) {
        for out in &mut self.outputs {
            if let Some(fid) = out.pending_frame.take() {
                let _ = self.conn.send(fid, WLR_SCREENCOPY_FRAME_DESTROY, &[]);
            }
            if let Some(shm) = out.shm.take() {
                let _ = self.conn.send(shm.buffer_id, WL_BUFFER_DESTROY, &[]);
                let _ = self.conn.send(shm.pool_id, WL_SHM_POOL_DESTROY, &[]);
            }
        }
        let _ = self.conn.send(self.mgr_id, WLR_SCREENCOPY_MGR_DESTROY, &[]);
    }
}

/// Unified Wayland capture backend:
/// - KWin: `zkde_screencast_unstable_v1` → PipeWire DMA-BUF (zero-copy, zero prompt)
/// - wlroots (Sway, Hyprland, River, LabWC, Wayfire): `zwlr_screencopy_manager_v1` (zero prompt over SSH)
/// - GNOME/Mutter, Niri, COSMIC, or window/forced PipeWire: `org.freedesktop.portal.ScreenCast` → PipeWire DMA-BUF/MemFd
pub enum WaylandCapture {
    PipeWire(PipeWireCapture),
    WlrScreencopy(WlrScreencopyCapture),
}

impl WaylandCapture {
    pub fn open_for_source(
        display: &WaylandDisplay,
        source: &Source,
        fps: u32,
        allow_dmabuf: bool,
        force_pipewire: bool,
        cursor_metadata: bool,
    ) -> Result<Self> {
        let target = display.capture_target_for(source, force_pipewire);
        match target {
            CaptureTarget::WlrOutput { ref name } => {
                match WlrScreencopyCapture::open_output(Some(name), cursor_metadata) {
                    Ok(cap) => Ok(Self::WlrScreencopy(cap)),
                    Err(e) => {
                        eprintln!(
                            "wlr-screencopy unavailable ({e:#}); falling back to XDG ScreenCast portal"
                        );
                        Ok(Self::PipeWire(PipeWireCapture::open_target(
                            CaptureTarget::Portal {
                                source_kind: "screen".into(),
                                key: format!("screen-{name}"),
                            },
                            fps,
                            allow_dmabuf,
                            cursor_metadata,
                        )?))
                    }
                }
            }
            CaptureTarget::WlrLayout => {
                match WlrScreencopyCapture::open_output(None, cursor_metadata) {
                    Ok(cap) => Ok(Self::WlrScreencopy(cap)),
                    Err(e) => {
                        eprintln!(
                            "wlr-screencopy unavailable ({e:#}); falling back to XDG ScreenCast portal"
                        );
                        Ok(Self::PipeWire(PipeWireCapture::open_target(
                            CaptureTarget::Portal {
                                source_kind: "layout".into(),
                                key: "layout".into(),
                            },
                            fps,
                            allow_dmabuf,
                            cursor_metadata,
                        )?))
                    }
                }
            }
            other => Ok(Self::PipeWire(PipeWireCapture::open_target(
                other,
                fps,
                allow_dmabuf,
                cursor_metadata,
            )?)),
        }
    }

    pub fn open_portal(fps: u32, cursor_metadata: bool) -> Result<Self> {
        Ok(Self::PipeWire(PipeWireCapture::open(fps, cursor_metadata)?))
    }

    pub fn dimensions(&self) -> Option<(u32, u32)> {
        match self {
            Self::PipeWire(p) => p.dimensions(),
            Self::WlrScreencopy(w) => Some(w.dimensions()),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::PipeWire(p) => p.name(),
            Self::WlrScreencopy(w) => w.name(),
        }
    }

    pub fn take_damage(&mut self) -> Option<bool> {
        match self {
            Self::PipeWire(p) => p.take_damage(),
            Self::WlrScreencopy(w) => w.take_damage(),
        }
    }

    pub fn disable_gpu(&mut self, error: &anyhow::Error) {
        if let Self::PipeWire(p) = self {
            p.disable_gpu(error);
        }
    }

    pub fn reset_cursor(&mut self) {
        match self {
            Self::PipeWire(p) => p.reset_cursor(),
            Self::WlrScreencopy(w) => w.reset_cursor(),
        }
    }

    pub fn current_cursor_shape(&self) -> Option<CursorShapeData> {
        match self {
            Self::PipeWire(p) => p.current_cursor_shape(),
            Self::WlrScreencopy(w) => w.current_cursor_shape(),
        }
    }

    pub fn poll_cursor(&mut self, source: &Source) -> Option<CursorPoll> {
        match self {
            Self::PipeWire(p) => p.poll_cursor(source),
            Self::WlrScreencopy(w) => w.poll_cursor(source),
        }
    }

    pub fn frame(&mut self) -> Result<CapturedFrame> {
        match self {
            Self::PipeWire(p) => p.frame(),
            Self::WlrScreencopy(w) => w.frame(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipewire_library_loads_and_spa_pod_round_trips() {
        assert!(
            pipewire_available(),
            "libpipewire-0.3.so.0 should load dynamically on Linux"
        );
        // Build a synthetic SPA_PARAM_Format pod and verify our parser extracts format/size/modifier.
        let mut b = PodBuf::new();
        let obj = b.begin_object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_FORMAT);
        b.prop_id(SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
        b.prop_id(SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
        b.prop_id(SPA_FORMAT_VIDEO_FORMAT, SPA_VIDEO_FORMAT_BGRA);
        b.prop_rect(SPA_FORMAT_VIDEO_SIZE, 3840, 2160);
        b.prop_long(SPA_FORMAT_VIDEO_MODIFIER, 0x0100_0000_0000_0002);
        b.end_object(obj);

        let parsed = unsafe { parse_format_pod(b.as_ptr()) }.expect("parse_format_pod failed");
        assert_eq!(parsed.spa_format, SPA_VIDEO_FORMAT_BGRA);
        assert_eq!(parsed.width, 3840);
        assert_eq!(parsed.height, 2160);
        assert_eq!(parsed.modifier, 0x0100_0000_0000_0002);
        assert!(parsed.has_modifier);
        assert!(!parsed.modifier_needs_fixate);
        assert_eq!(parsed.drm_fourcc(), u32::from_le_bytes(*b"AR24"));

        // Verify unfixated modifier choice pod triggers fixation and prefers linear (0) when offered.
        let mut c = PodBuf::new();
        let obj = c.begin_object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_FORMAT);
        c.prop_id(SPA_FORMAT_VIDEO_FORMAT, SPA_VIDEO_FORMAT_BGRX);
        c.prop_rect(SPA_FORMAT_VIDEO_SIZE, 2560, 1440);
        c.prop_dmabuf_modifier_unfixated();
        c.end_object(obj);
        let parsed_choice =
            unsafe { parse_format_pod(c.as_ptr()) }.expect("parse choice pod failed");
        assert!(parsed_choice.has_modifier);
        assert!(parsed_choice.modifier_needs_fixate);
        assert_eq!(parsed_choice.modifier, 0);

        // Verify EnumFormat, fixated format, and ParamBuffers pods are properly 8-byte aligned.
        let enum_pod = build_enum_format_pod(60, true);
        assert!(enum_pod.words.len().is_multiple_of(2));
        let fix_pod = build_fixated_format_pod(parsed, 60);
        assert!(fix_pod.words.len().is_multiple_of(2));
        let buf_pod = build_param_buffers_pod(true);
        assert!(buf_pod.words.len().is_multiple_of(2));
    }

    #[test]
    fn wayland_wire_encoding_round_trips_strings_and_ints() {
        let mut buf = WlBuf::new();
        buf.u32(42);
        buf.i32(-128);
        buf.string("Virtual-Sunshine");
        buf.fixed(2048.5);
        assert!(buf.bytes.len().is_multiple_of(4));

        let mut r = WlReader::new(&buf.bytes);
        assert_eq!(r.u32(), Some(42));
        assert_eq!(r.i32(), Some(-128));
        assert_eq!(r.string().as_deref(), Some("Virtual-Sunshine"));
        assert_eq!(r.i32(), Some((2048.5 * 256.0) as i32));
    }

    #[test]
    fn wayland_hidpi_coordinate_mapping_maps_physical_pixels_to_logical_output() {
        let sink = WaylandInputSink {
            fake_input: None,
            wlr_input: None,
            uinput: None,
            coords: WaylandCoordinateMap {
                workspace: LogicalRect {
                    x: 2048.0,
                    y: 0.0,
                    width: 2560.0,
                    height: 1440.0,
                },
                sources: HashMap::from([(
                    1,
                    LogicalRect {
                        x: 2048.0,
                        y: 0.0,
                        width: 2560.0,
                        height: 1440.0,
                    },
                )]),
            },
            screen_locked: false,
            display_asleep: false,
            last_wake: None,
        };
        let src = Source {
            id: 1,
            title: "Full screen layout".into(),
            app: String::new(),
            kind: "layout".into(),
            x: 2048,
            y: 0,
            width: 3840,
            height: 2160,
            parent: None,
            primary: true,
            refresh_hz: Some(60),
        };
        let (lx0, ly0) = sink.map_to_logical(&src, 0, 0);
        assert!((lx0 - 2048.0).abs() < 1e-6 && ly0.abs() < 1e-6);
        let (lxm, lym) = sink.map_to_logical(&src, 1920, 1080);
        assert!((lxm - (2048.0 + 1280.0)).abs() < 1e-6);
        assert!((lym - 720.0).abs() < 1e-6);
    }

    #[test]
    fn wayland_capture_target_selects_kwin_wlr_and_portal_properly() {
        let out = WaylandOutput {
            global_name: 1,
            name: "DP-1".into(),
            logical_x: 0,
            logical_y: 0,
            logical_width: 1920,
            logical_height: 1080,
            physical_width: 1920,
            physical_height: 1080,
            primary: true,
            refresh_hz: Some(144),
        };
        let screen_src = Source {
            id: screen_id_from_name("DP-1"),
            title: "DP-1".into(),
            app: String::new(),
            kind: "screen".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            parent: None,
            primary: true,
            refresh_hz: Some(144),
        };
        // wlroots compositor (no KWin screencast, has wlr-screencopy)
        let wlr_disp = WaylandDisplay {
            display_name: "wayland:wayland-1".into(),
            snapshot: Mutex::new(WaylandSnapshot {
                outputs: vec![out.clone()],
                windows: Vec::new(),
                has_kwin_screencast: false,
                has_wlr_screencopy: true,
                workspace_logical: (0, 0, 1920, 1080),
                layout_physical: (1920, 1080),
            }),
        };
        assert!(matches!(
            wlr_disp.capture_target_for(&screen_src, false),
            CaptureTarget::WlrOutput { ref name } if name == "DP-1"
        ));
        assert!(matches!(
            wlr_disp.capture_target_for(&screen_src, true),
            CaptureTarget::Portal { ref source_kind, .. } if source_kind == "screen"
        ));

        // GNOME/Mutter or Niri (no KWin screencast, no wlr-screencopy -> Portal)
        let gnome_disp = WaylandDisplay {
            display_name: "wayland:wayland-0".into(),
            snapshot: Mutex::new(WaylandSnapshot {
                outputs: vec![out],
                windows: Vec::new(),
                has_kwin_screencast: false,
                has_wlr_screencopy: false,
                workspace_logical: (0, 0, 1920, 1080),
                layout_physical: (1920, 1080),
            }),
        };
        assert!(matches!(
            gnome_disp.capture_target_for(&screen_src, false),
            CaptureTarget::Portal { ref source_kind, .. } if source_kind == "screen"
        ));

        // Verify WlReader::array_u32 round-trip for zwlr_foreign_toplevel state arrays.
        let mut buf = WlBuf::new();
        buf.u32(8); // 2 u32 elements
        buf.u32(WLR_TOPLEVEL_STATE_MAXIMIZED);
        buf.u32(WLR_TOPLEVEL_STATE_ACTIVATED);
        let mut r = WlReader::new(&buf.bytes);
        assert_eq!(
            r.array_u32(),
            Some(vec![WLR_TOPLEVEL_STATE_MAXIMIZED, WLR_TOPLEVEL_STATE_ACTIVATED])
        );

        // Verify default XKB keymap generation works on Linux when libxkbcommon is installed.
        let km = build_default_xkb_keymap().expect("build_default_xkb_keymap");
        assert!(km.len() > 100 && km.ends_with(&[0]));
    }

    #[test]
    fn spa_meta_cursor_parses_bitmap_hotspot_position_hidden_and_video_check() {
        // Verify ParamMeta cursor pod is 8-byte aligned.
        let meta_pod = build_param_meta_cursor_pod();
        assert!(meta_pod.words.len().is_multiple_of(2));

        // Verify portal cursor mode priority: Metadata > Embedded > Hidden when cursor_metadata=true.
        assert_eq!(
            select_portal_cursor_mode(1 | 2 | 4, true),
            (Some(4), PipeWireCursorMode::Metadata)
        );
        assert_eq!(
            select_portal_cursor_mode(1 | 2, true),
            (Some(2), PipeWireCursorMode::Embedded)
        );
        assert_eq!(
            select_portal_cursor_mode(1, true),
            (Some(1), PipeWireCursorMode::Hidden)
        );
        assert_eq!(
            select_portal_cursor_mode(1 | 2 | 4, false),
            (Some(2), PipeWireCursorMode::Embedded)
        );

        // Build a synthetic SPA_META_Cursor buffer with a 2x2 BGRA bitmap and hotspot (1, 0).
        let cursor_hdr_len = std::mem::size_of::<SpaMetaCursor>();
        let bmp_hdr_len = std::mem::size_of::<SpaMetaBitmap>();
        let pixels: [u8; 16] = [
            0x11, 0x55, 0xAA, 0xFF, // BGRA -> RGBA (0xAA, 0x55, 0x11, 0xFF)
            0x10, 0x20, 0x40, 0x80, // BGRA -> RGBA (0x40, 0x20, 0x10, 0x80)
            0x00, 0x00, 0x00, 0x00, // transparent
            0xFF, 0xFF, 0xFF, 0xFF, // white
        ];
        let mut blob = vec![0u8; cursor_hdr_len + bmp_hdr_len + pixels.len()];
        let cursor_hdr = SpaMetaCursor {
            id: 1,
            flags: 0,
            position: SpaPoint { x: 320, y: 240 },
            hotspot: SpaPoint { x: 1, y: 0 },
            bitmap_offset: cursor_hdr_len as u32,
        };
        let bmp_hdr = SpaMetaBitmap {
            format: SPA_VIDEO_FORMAT_BGRA,
            size: SpaRectangle {
                width: 2,
                height: 2,
            },
            stride: 8,
            offset: bmp_hdr_len as u32,
        };
        unsafe {
            ptr::write_unaligned(blob.as_mut_ptr().cast::<SpaMetaCursor>(), cursor_hdr);
            ptr::write_unaligned(
                blob.as_mut_ptr().add(cursor_hdr_len).cast::<SpaMetaBitmap>(),
                bmp_hdr,
            );
        }
        blob[cursor_hdr_len + bmp_hdr_len..].copy_from_slice(&pixels);

        let mut meta = SpaMeta {
            meta_type: SPA_META_CURSOR,
            size: blob.len() as u32,
            data: blob.as_mut_ptr().cast(),
        };
        let mut chunk = SpaChunk {
            offset: 0,
            size: 0, // cursor-only buffer
            stride: 0,
            flags: 0,
        };
        let mut data = SpaData {
            data_type: SPA_DATA_MEM_PTR,
            flags: 0,
            fd: -1,
            mapoffset: 0,
            maxsize: 0,
            data: ptr::null_mut(),
            chunk: &mut chunk,
        };
        let spa_buf = SpaBuffer {
            n_metas: 1,
            n_datas: 1,
            metas: &mut meta,
            datas: &mut data,
        };

        assert!(
            unsafe { !spa_buffer_has_video(&spa_buf) },
            "cursor-only buffer with chunk.size == 0 must not be treated as video"
        );

        let mut state = PipeWireCursorState::default();
        unsafe { parse_spa_meta_cursor(&spa_buf, &mut state) };
        assert_eq!(state.shape_gen, 1);
        assert_eq!(state.pos, Some((320, 240)));
        assert!(!state.hidden);
        let shape = state.shape.as_ref().expect("cursor shape parsed");
        assert_eq!((shape.width, shape.height, shape.xhot, shape.yhot), (2, 2, 1, 0));
        assert_eq!(
            shape.rgba,
            vec![
                0xAA, 0x55, 0x11, 0xFF, //
                0x40, 0x20, 0x10, 0x80, //
                0x00, 0x00, 0x00, 0x00, //
                0xFF, 0xFF, 0xFF, 0xFF, //
            ]
        );

        // Position-only update (bitmap_offset = 0) must keep existing shape and shape_gen.
        let move_hdr = SpaMetaCursor {
            id: 1,
            flags: 0,
            position: SpaPoint { x: 400, y: 500 },
            hotspot: SpaPoint { x: 0, y: 0 },
            bitmap_offset: 0,
        };
        unsafe {
            ptr::write_unaligned(blob.as_mut_ptr().cast::<SpaMetaCursor>(), move_hdr);
            parse_spa_meta_cursor(&spa_buf, &mut state);
        }
        assert_eq!(state.shape_gen, 1);
        assert_eq!(state.pos, Some((400, 500)));
        assert!(!state.hidden);

        // Hidden cursor bitmap (offset = 0) must switch to 1x1 transparent and bump shape_gen.
        let hidden_bmp = SpaMetaBitmap {
            format: SPA_VIDEO_FORMAT_BGRA,
            size: SpaRectangle {
                width: 0,
                height: 0,
            },
            stride: 0,
            offset: 0,
        };
        unsafe {
            ptr::write_unaligned(blob.as_mut_ptr().cast::<SpaMetaCursor>(), cursor_hdr);
            ptr::write_unaligned(
                blob.as_mut_ptr().add(cursor_hdr_len).cast::<SpaMetaBitmap>(),
                hidden_bmp,
            );
            parse_spa_meta_cursor(&spa_buf, &mut state);
        }
        assert_eq!(state.shape_gen, 2);
        assert!(state.hidden);
        assert_eq!(state.shape, Some(CursorShapeData::hidden()));
    }

    #[test]
    #[ignore = "requires an active Wayland/KWin session with a visible cursor"]
    fn live_kwin_pipewire_cursor_metadata_smoke() {
        let Ok(display) = WaylandDisplay::open() else {
            eprintln!("No Wayland display; skipping live KWin cursor metadata test");
            return;
        };
        if !display.has_kwin_screencast() {
            eprintln!("KWin screencast not available; skipping live KWin cursor metadata test");
            return;
        }
        let Ok(sources) = display.select(&Selection::Layout) else {
            return;
        };
        let Some(mut src) = sources.into_iter().next() else {
            return;
        };
        let target = display.capture_target_for(&src, true);
        let mut cap = PipeWireCapture::open_target(target, 30, true, true)
            .expect("open KWin PipeWire capture with cursor metadata");
        if let Some((w, h)) = cap.dimensions() {
            src.width = w;
            src.height = h;
        }
        let frame = cap.frame().expect("capture live KWin PipeWire frame");
        assert!(
            matches!(frame, CapturedFrame::Gpu(_) | CapturedFrame::Cpu(_)),
            "expected valid captured frame"
        );
        // Wait briefly for cursor metadata to arrive (initial buffer usually carries it).
        let mut got_poll = None;
        for _ in 0..20 {
            if let Some(poll) = cap.poll_cursor(&src) {
                got_poll = Some(poll);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let poll = got_poll.expect("expected SPA_META_Cursor update from live KWin stream");
        eprintln!(
            "live KWin cursor metadata: shape={:?} pos={:?} backend={}",
            poll.shape.as_ref().map(|s| (s.width, s.height, s.xhot, s.yhot, s.rgba.len())),
            poll.pos,
            cap.name(),
        );
        assert!(
            poll.shape.is_some() || poll.pos.is_some(),
            "expected cursor shape or position from live KWin"
        );
        drop(cap);

        // Compare CPU frames from METADATA (no cursor in video) vs EMBEDDED (cursor baked in)
        // to verify exact cursor omission, bounding box alignment (position vs hotspot), and pixel format.
        let target_meta = display.capture_target_for(&src, true);
        let target_emb = display.capture_target_for(&src, true);
        let mut cap_meta = PipeWireCapture::open_target(target_meta, 30, false, true)
            .expect("open KWin CPU capture (metadata)");
        let mut cap_emb = PipeWireCapture::open_target(target_emb, 30, false, false)
            .expect("open KWin CPU capture (embedded)");
        let f_meta = cap_meta.frame().expect("meta cpu frame");
        let f_emb = cap_emb.frame().expect("emb cpu frame");
        let poll_meta = cap_meta.poll_cursor(&src);
        if let (CapturedFrame::Cpu(vm), CapturedFrame::Cpu(ve)) = (f_meta, f_emb) {
            let w = vm.width().min(ve.width()) as usize;
            let h = vm.height().min(ve.height()) as usize;
            let sm = vm.stride(0);
            let se = ve.stride(0);
            let dm = vm.data(0);
            let de = ve.data(0);
            let (mut min_x, mut min_y, mut max_x, mut max_y, mut diff_cnt) =
                (usize::MAX, usize::MAX, 0usize, 0usize, 0usize);
            for y in 0..h {
                for x in 0..w {
                    let om = y * sm + x * 4;
                    let oe = y * se + x * 4;
                    if dm[om..om + 3] != de[oe..oe + 3] {
                        diff_cnt += 1;
                        min_x = min_x.min(x);
                        min_y = min_y.min(y);
                        max_x = max_x.max(x);
                        max_y = max_y.max(y);
                    }
                }
            }
            eprintln!(
                "METADATA vs EMBEDDED diff: count={diff_cnt} bbox=({min_x}..={max_x}, {min_y}..={max_y}) meta_poll={:?}",
                poll_meta.as_ref().map(|p| (
                    p.shape.as_ref().map(|s| (s.width, s.height, s.xhot, s.yhot)),
                    p.pos
                ))
            );
            if let Some(shape) = poll_meta.as_ref().and_then(|p| p.shape.as_ref()) {
                let (mut smin_x, mut smin_y, mut smax_x, mut smax_y) =
                    (usize::MAX, usize::MAX, 0usize, 0usize);
                for y in 0..shape.height as usize {
                    for x in 0..shape.width as usize {
                        let a = shape.rgba[(y * shape.width as usize + x) * 4 + 3];
                        if a > 0 {
                            smin_x = smin_x.min(x);
                            smin_y = smin_y.min(y);
                            smax_x = smax_x.max(x);
                            smax_y = smax_y.max(y);
                        }
                    }
                }
                eprintln!(
                    "shape opaque bbox inside bitmap: ({smin_x}..={smax_x}, {smin_y}..={smax_y})"
                );
                if let Some((cx, cy, true)) = poll_meta.as_ref().and_then(|p| p.pos)
                    && diff_cnt > 0
                    && diff_cnt <= usize::from(shape.width) * usize::from(shape.height)
                {
                    let exp_min_x = (cx - i32::from(shape.xhot) + smin_x as i32).max(0) as usize;
                    let exp_max_x = (cx - i32::from(shape.xhot) + smax_x as i32).max(0) as usize;
                    let exp_min_y = (cy - i32::from(shape.yhot) + smin_y as i32).max(0) as usize;
                    let exp_max_y = (cy - i32::from(shape.yhot) + smax_y as i32).max(0) as usize;
                    assert!(
                        min_x >= exp_min_x.saturating_sub(1)
                            && max_x <= exp_max_x + 1
                            && min_y >= exp_min_y.saturating_sub(1)
                            && max_y <= exp_max_y + 1,
                        "METADATA vs EMBEDDED diff bbox ({min_x}..={max_x}, {min_y}..={max_y}) did not match cursor metadata bbox ({exp_min_x}..={exp_max_x}, {exp_min_y}..={exp_max_y})"
                    );
                }
            }
        }
    }

    #[test]
    fn wayland_refresh_mhz_to_hz_rounds_and_bounds_cleanly() {
        assert_eq!(wayland_refresh_mhz_to_hz(59_950), Some(60));
        assert_eq!(wayland_refresh_mhz_to_hz(60_000), Some(60));
        assert_eq!(wayland_refresh_mhz_to_hz(119_880), Some(120));
        assert_eq!(wayland_refresh_mhz_to_hz(143_998), Some(144));
        assert_eq!(wayland_refresh_mhz_to_hz(29_970), Some(30));
        assert_eq!(wayland_refresh_mhz_to_hz(360_000), Some(240));
        assert_eq!(wayland_refresh_mhz_to_hz(0), None);
        assert_eq!(wayland_refresh_mhz_to_hz(-60_000), None);
    }

    #[test]
    fn wayland_snapshot_handles_lock_screen_minimized_and_offscreen_for_app_and_window() {
        let out0 = WaylandOutput {
            global_name: 1,
            name: "DP-1".into(),
            logical_x: 0,
            logical_y: 0,
            logical_width: 1920,
            logical_height: 1080,
            physical_width: 1920,
            physical_height: 1080,
            primary: true,
            refresh_hz: Some(60),
        };
        let out1 = WaylandOutput {
            global_name: 2,
            name: "DP-2".into(),
            logical_x: 1920,
            logical_y: 0,
            logical_width: 2560,
            logical_height: 1440,
            physical_width: 2560,
            physical_height: 1440,
            primary: false,
            refresh_hz: Some(144),
        };
        let mk_win = |uuid: &str, app: &str, title: &str, x: i32, y: i32, w: u32, h: u32, state: u32| {
            WaylandWindow {
                uuid: uuid.into(),
                id: window_id_from_uuid(uuid),
                title: title.into(),
                app: app.into(),
                logical_x: x,
                logical_y: y,
                logical_width: w,
                logical_height: h,
                physical_width: w,
                physical_height: h,
                state,
                unmapped: false,
                parent_uuid: None,
            }
        };
        let visible = mk_win("w-vis", "konsole", "Konsole", 2100, 100, 900, 600, 0);
        let parked_offscreen = mk_win("w-park", "konsole", "Konsole helper", -10000, -10000, 400, 300, 0);
        let only_offscreen = mk_win("w-off", "offapp", "OffApp", 6000, 200, 800, 600, 0);
        let partial_offscreen = mk_win("w-part", "partapp", "PartApp", -150, 50, 400, 300, 0);
        let minimized = mk_win("w-min", "minapp", "MinApp", 100, 100, 800, 600, PLASMA_WIN_STATE_MINIMIZED);
        let locker_win = mk_win("w-lock", "swaylock", "swaylock", 0, 0, 1920, 1080, 0);

        let snap = WaylandSnapshot {
            outputs: vec![out0.clone(), out1.clone()],
            windows: vec![
                visible.clone(),
                parked_offscreen.clone(),
                only_offscreen.clone(),
                partial_offscreen.clone(),
                minimized.clone(),
                locker_win.clone(),
            ],
            has_kwin_screencast: true,
            has_wlr_screencopy: false,
            workspace_logical: (0, 0, 4480, 1440),
            layout_physical: (4480, 1440),
        };

        // 1. snapshot_sources excludes minimized, completely off-screen, and locker windows,
        //    while keeping visible and partially off-screen windows.
        let all = WaylandDisplay::snapshot_sources(&snap);
        let win_ids: Vec<u64> = all.iter().filter(|s| s.kind == "window").map(|s| s.id).collect();
        assert!(win_ids.contains(&visible.id));
        assert!(win_ids.contains(&partial_offscreen.id));
        assert!(!win_ids.contains(&parked_offscreen.id));
        assert!(!win_ids.contains(&only_offscreen.id));
        assert!(!win_ids.contains(&minimized.id));
        assert!(!win_ids.contains(&locker_win.id));

        // 2. Unlocked --app konsole returns ONLY the visible window (ignoring parked off-screen helper).
        let (_, eff, st) =
            WaylandDisplay::resolve_snapshot_selection(&snap, &Selection::App("konsole".into()), false)
                .unwrap();
        assert_eq!(st, StreamStatus::Active);
        assert_eq!(eff.len(), 1);
        assert_eq!(eff[0].id, visible.id);

        // 3. Locked --app konsole substitutes DP-2 (the output containing konsole) and reports ScreenLocked!
        let (_, eff, st) =
            WaylandDisplay::resolve_snapshot_selection(&snap, &Selection::App("konsole".into()), true)
                .unwrap();
        assert_eq!(
            st,
            StreamStatus::ScreenLocked {
                locker: "Wayland lock screen".into()
            }
        );
        assert_eq!(eff.len(), 1);
        assert_eq!(eff[0].kind, "screen");
        assert_eq!(eff[0].title, "DP-2");

        // 4. Locked --window on minimized window substitutes primary DP-1 and reports ScreenLocked!
        let (_, eff, st) =
            WaylandDisplay::resolve_snapshot_selection(&snap, &Selection::Window(minimized.id), true)
                .unwrap();
        assert_eq!(
            st,
            StreamStatus::ScreenLocked {
                locker: "Wayland lock screen".into()
            }
        );
        assert_eq!(eff.len(), 1);
        assert_eq!(eff[0].title, "DP-1");

        // 5. Unlocked --app / --window on completely off-screen window reports AppMinimized / WindowMinimized.
        let (_, eff, st) =
            WaylandDisplay::resolve_snapshot_selection(&snap, &Selection::App("offapp".into()), false)
                .unwrap();
        assert!(eff.is_empty());
        assert_eq!(st, StreamStatus::AppMinimized { app: "offapp".into() });

        let (_, eff, st) =
            WaylandDisplay::resolve_snapshot_selection(&snap, &Selection::Window(only_offscreen.id), false)
                .unwrap();
        assert!(eff.is_empty());
        assert_eq!(
            st,
            StreamStatus::WindowMinimized {
                id: only_offscreen.id,
                title: "OffApp".into()
            }
        );

        // 6. Unlocked --app on minimized app reports AppMinimized; nonexistent app reports WaitingForApp.
        let (_, eff, st) =
            WaylandDisplay::resolve_snapshot_selection(&snap, &Selection::App("minapp".into()), false)
                .unwrap();
        assert!(eff.is_empty());
        assert_eq!(st, StreamStatus::AppMinimized { app: "minapp".into() });

        let (_, eff, st) =
            WaylandDisplay::resolve_snapshot_selection(&snap, &Selection::App("ghost".into()), false)
                .unwrap();
        assert!(eff.is_empty());
        assert_eq!(st, StreamStatus::WaitingForApp { app: "ghost".into() });
    }
}
