//! Safe, opt-in clipboard text synchronization for `iroh-view`.
//!
//! Terminology note (relative to VM / guest-host usage):
//! - Remote desktop (`iroh-view host`, e.g. a guest VM) -> Local viewer (`iroh-view view`,
//!   e.g. the user's laptop): **ON by default** when clipboard sync is enabled.
//! - Local viewer (`iroh-view view`) -> Remote desktop (`iroh-view host`): **OFF by default**
//!   on every new session, never persisted as on, and strictly opt-in via either an explicit
//!   per-session toggle or an explicit one-shot send action.
//!
//! Enforcement happens on the local viewer (host) side at three independent non-UI layers:
//! 1. The local clipboard worker does NOT watch or read local clipboard changes while
//!    `local_to_remote` is disabled.
//! 2. [`ClipboardController::on_local_clipboard_change`] refuses to construct an outbound
//!    message while `local_to_remote` is disabled.
//! 3. [`ClipboardSendGate`] in the viewer's QUIC writer task drops any outbound
//!    `ClientMessage::Clipboard` unless continuous send is enabled or an explicit one-shot
//!    permit was granted.
//!
//! Supported format: plain UTF-8 text on the standard `CLIPBOARD` selection up to
//! [`crate::protocol::MAX_CLIPBOARD_BYTES`] (256 KiB). Images, files, rich formatting, and
//! X11/Wayland `PRIMARY` selections are intentionally ignored. Clipboard contents are never
//! logged.

use crate::protocol::{ClientMessage, ClipboardText, MAX_CLIPBOARD_BYTES};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(windows)]
pub use crate::win32_clipboard::ClipboardWorker;
#[cfg(unix)]
pub use unix_clipboard::ClipboardWorker;

/// Supported MIME types for UTF-8 plain text (in preference order).
const TEXT_MIME_PREFERENCE: &[&str] = &[
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
];

/// Current clipboard sync direction displayed in the viewer UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardDirection {
    /// Clipboard sync is disabled (`--no-clipboard`, local same-display default, or unsupported peer).
    Disabled,
    /// Safe default: remote (`iroh-view host` / guest) -> local (`iroh-view view` / host) only.
    RemoteToLocalOnly,
    /// Per-session opt-in: both remote -> local and local -> remote active for this session only.
    TwoWay,
}

impl ClipboardDirection {
    /// Compact tag appended to the viewer window title so direction is always visible.
    pub fn title_tag(self) -> &'static str {
        match self {
            Self::Disabled => "[Clip: Off]",
            Self::RemoteToLocalOnly => "[Clip: Remote->Local]",
            Self::TwoWay => "[Clip: TWO-WAY!]",
        }
    }

    /// Human-readable status line for the Switcher modal and banners.
    pub fn status_label(self) -> &'static str {
        match self {
            Self::Disabled => "CLIPBOARD: DISABLED",
            Self::RemoteToLocalOnly => "CLIPBOARD: REMOTE -> LOCAL ONLY (SAFE DEFAULT)",
            Self::TwoWay => "CLIPBOARD: TWO-WAY (LOCAL <-> REMOTE THIS SESSION)",
        }
    }
}

/// Direction policy for a single viewer session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardPolicy {
    /// Allow remote (`iroh-view host` / guest) -> local (`iroh-view view` / host) clipboard sync.
    pub remote_to_local: bool,
    /// Allow local (`iroh-view view` / host) -> remote (`iroh-view host` / guest) clipboard sync.
    /// Always starts `false` on every new session and is never persisted.
    pub local_to_remote: bool,
}

impl Default for ClipboardPolicy {
    fn default() -> Self {
        Self {
            remote_to_local: true,
            local_to_remote: false,
        }
    }
}

/// Wire-level outbound enforcement gate shared with the viewer's QUIC control writer task.
///
/// With default initialization (`continuous_enabled = false`, `one_shot_permits = 0`),
/// [`ClipboardSendGate::allow_outbound_message`] rejects every `ClientMessage::Clipboard`,
/// guaranteeing at the transport boundary that no code path can transmit local clipboard
/// data to the remote desktop unless the user explicitly opted in.
pub struct ClipboardSendGate {
    continuous_enabled: AtomicBool,
    one_shot_permits: AtomicU64,
}

impl Default for ClipboardSendGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardSendGate {
    pub fn new() -> Self {
        Self {
            continuous_enabled: AtomicBool::new(false),
            one_shot_permits: AtomicU64::new(0),
        }
    }

    pub fn set_continuous(&self, enabled: bool) {
        self.continuous_enabled.store(enabled, Ordering::Release);
    }

    #[cfg(test)]
    pub fn is_continuous_enabled(&self) -> bool {
        self.continuous_enabled.load(Ordering::Acquire)
    }

    /// Grant permission to transmit exactly one `ClientMessage::Clipboard` over the wire.
    pub fn grant_one_shot(&self) {
        self.one_shot_permits.fetch_add(1, Ordering::AcqRel);
    }

    /// Consume a send permission for one outbound `ClientMessage::Clipboard`.
    pub fn consume_send_permission(&self) -> bool {
        let mut cur = self.one_shot_permits.load(Ordering::Acquire);
        while cur > 0 {
            match self.one_shot_permits.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(next) => cur = next,
            }
        }
        self.continuous_enabled.load(Ordering::Acquire)
    }

    /// Transport-layer gate called immediately before serializing any `ClientMessage`.
    pub fn allow_outbound_message(&self, msg: &ClientMessage) -> bool {
        match msg {
            ClientMessage::Clipboard { .. } => self.consume_send_permission(),
            _ => true,
        }
    }
}

/// Non-secret 128-bit fingerprint + length used for clipboard echo suppression so raw
/// clipboard text is not retained beyond the immediate transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextFingerprint {
    len: usize,
    h1: u64,
    h2: u64,
}

impl TextFingerprint {
    pub fn of(bytes: &[u8]) -> Self {
        let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
        let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
        for &b in bytes {
            h1 ^= u64::from(b);
            h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
            h2 = h2.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(b).wrapping_add(0x517c_c1b7);
        }
        Self {
            len: bytes.len(),
            h1,
            h2,
        }
    }
}

/// Error returned when an explicit one-shot local -> remote clipboard send cannot proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneShotError {
    Disabled,
    ReadOnly,
    Empty,
    TooLarge { bytes: usize, max: usize },
}

/// Viewer-side non-UI state machine enforcing clipboard direction policy and echo suppression.
pub struct ClipboardController {
    policy: ClipboardPolicy,
    can_send_to_remote: bool,
    last_synced_fp: Option<TextFingerprint>,
}

impl ClipboardController {
    /// Create a controller for a new session. `local_to_remote` is ALWAYS initialized `false`.
    pub fn new(clipboard_enabled: bool, can_send_to_remote: bool) -> Self {
        Self {
            policy: ClipboardPolicy {
                remote_to_local: clipboard_enabled,
                local_to_remote: false,
            },
            can_send_to_remote: clipboard_enabled && can_send_to_remote,
            last_synced_fp: None,
        }
    }

    #[cfg(test)]
    pub fn policy(&self) -> ClipboardPolicy {
        self.policy
    }

    pub fn can_send_to_remote(&self) -> bool {
        self.can_send_to_remote
    }

    pub fn is_local_to_remote_enabled(&self) -> bool {
        self.policy.local_to_remote
    }

    pub fn direction(&self) -> ClipboardDirection {
        if !self.policy.remote_to_local {
            ClipboardDirection::Disabled
        } else if self.policy.local_to_remote {
            ClipboardDirection::TwoWay
        } else {
            ClipboardDirection::RemoteToLocalOnly
        }
    }

    /// Explicitly enable or disable per-session continuous local -> remote clipboard sync.
    pub fn set_local_to_remote(
        &mut self,
        enabled: bool,
        gate: &ClipboardSendGate,
    ) -> std::result::Result<bool, &'static str> {
        if enabled {
            if !self.policy.remote_to_local {
                gate.set_continuous(false);
                return Err("Clipboard sync is disabled for this session");
            }
            if !self.can_send_to_remote {
                gate.set_continuous(false);
                return Err("Remote clipboard writes are blocked in read-only (--no-input) mode");
            }
        }
        self.policy.local_to_remote = enabled;
        gate.set_continuous(enabled);
        Ok(self.policy.local_to_remote)
    }

    /// Handle clipboard text received from the remote desktop (`iroh-view host` / guest).
    /// Returns `Some(text)` to write into the local clipboard, or `None` if disabled/echo/invalid.
    pub fn on_remote_clipboard(&mut self, text: ClipboardText) -> Option<String> {
        if !self.policy.remote_to_local {
            return None;
        }
        if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
            return None;
        }
        let fp = TextFingerprint::of(text.as_str().as_bytes());
        if self.last_synced_fp == Some(fp) {
            return None;
        }
        self.last_synced_fp = Some(fp);
        Some(text.into_inner())
    }

    /// Handle a local clipboard change event from the viewer's desktop.
    ///
    /// Hard-enforced: when `local_to_remote` is `false` (the default), this ALWAYS returns
    /// `None` without touching state or constructing any outbound message.
    pub fn on_local_clipboard_change(&mut self, text: String) -> Option<ClientMessage> {
        if !self.policy.local_to_remote || !self.can_send_to_remote {
            return None;
        }
        if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
            return None;
        }
        let fp = TextFingerprint::of(text.as_bytes());
        if self.last_synced_fp == Some(fp) {
            return None;
        }
        let validated = ClipboardText::new(text).ok()?;
        self.last_synced_fp = Some(fp);
        Some(ClientMessage::Clipboard { text: validated })
    }

    /// Prepare an explicit user-triggered one-shot send of the current local clipboard text
    /// without turning on continuous local -> remote sync.
    pub fn prepare_one_shot_send(
        &mut self,
        text: Option<String>,
        gate: &ClipboardSendGate,
    ) -> std::result::Result<(ClientMessage, usize), OneShotError> {
        if !self.policy.remote_to_local {
            return Err(OneShotError::Disabled);
        }
        if !self.can_send_to_remote {
            return Err(OneShotError::ReadOnly);
        }
        let Some(text) = text else {
            return Err(OneShotError::Empty);
        };
        if text.is_empty() {
            return Err(OneShotError::Empty);
        }
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Err(OneShotError::TooLarge {
                bytes: text.len(),
                max: MAX_CLIPBOARD_BYTES,
            });
        }
        let len = text.len();
        let fp = TextFingerprint::of(text.as_bytes());
        let validated = ClipboardText::new(text).map_err(|_| OneShotError::TooLarge {
            bytes: len,
            max: MAX_CLIPBOARD_BYTES,
        })?;
        self.last_synced_fp = Some(fp);
        gate.grant_one_shot();
        Ok((ClientMessage::Clipboard { text: validated }, len))
    }
}

/// Host-side (`iroh-view host` / guest) echo suppression helper so text applied from the viewer
/// does not immediately bounce back as a fresh `ServerMessage::Clipboard`.
#[derive(Default)]
pub struct HostClipboardFilter {
    last_fp: Option<TextFingerprint>,
}

impl HostClipboardFilter {
    pub fn accept_local_change(&mut self, text: String) -> Option<ClipboardText> {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
            return None;
        }
        let fp = TextFingerprint::of(text.as_bytes());
        if self.last_fp == Some(fp) {
            return None;
        }
        let validated = ClipboardText::new(text).ok()?;
        self.last_fp = Some(fp);
        Some(validated)
    }

    pub fn record_remote_write(&mut self, text: &ClipboardText) {
        self.last_fp = Some(TextFingerprint::of(text.as_str().as_bytes()));
    }
}

/// Pick the best supported plain-text MIME type from an offered list.
/// Returns `None` for non-text offers (images, files, URIs, binary data).
pub fn select_text_mime(offered: &[String]) -> Option<&'static str> {
    for &preferred in TEXT_MIME_PREFERENCE {
        if offered.iter().any(|m| m == preferred) {
            return Some(preferred);
        }
    }
    None
}

#[cfg(unix)]
mod unix_clipboard {
    use super::*;
    use anyhow::{Context, Result, bail, ensure};
    use std::{
        collections::{HashMap, VecDeque},
        ffi::{CString, c_int, c_uchar, c_ulong, c_void},
        io::{Read, Write},
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
            unix::net::UnixStream,
        },
        path::PathBuf,
        ptr,
        sync::{Arc, OnceLock, mpsc},
        thread,
    };
    use x11_dl::xlib;

// ============================================================================
// Worker thread interface (shared by host and viewer)
// ============================================================================

enum WorkerCommand {
    SetText(String),
    SetWatchLocal(bool),
    ReadOnce(mpsc::SyncSender<Result<Option<String>>>),
    Shutdown,
}

struct EventFd(OwnedFd);

impl EventFd {
    fn new() -> Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        ensure!(fd >= 0, "eventfd failed: {}", std::io::Error::last_os_error());
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn raw(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    fn signal(&self) {
        let val: u64 = 1;
        unsafe {
            let _ = libc::write(self.raw(), (&val as *const u64).cast(), 8);
        }
    }

    fn drain(&self) {
        let mut buf = [0u8; 8];
        while unsafe { libc::read(self.raw(), buf.as_mut_ptr().cast(), 8) } > 0 {}
    }
}

/// Background OS thread owning the desktop clipboard connection (Wayland data-control or X11
/// `CLIPBOARD` selection).
pub struct ClipboardWorker {
    backend_name: &'static str,
    cmd_tx: Option<mpsc::SyncSender<WorkerCommand>>,
    wake: Arc<EventFd>,
    shutdown: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ClipboardWorker {
    /// Start a clipboard worker for the current graphical session.
    ///
    /// - `prefer_wayland`: try Wayland `ext_data_control_manager_v1` / `zwlr_data_control_manager_v1`
    ///   first, falling back to X11 (XWayland) if unavailable.
    /// - `initial_watch_local`: MUST be `false` on the viewer so local clipboard changes are never
    ///   watched or read under the default policy, and `true` on the remote host so guest copies
    ///   flow to the viewer.
    pub fn spawn<F>(prefer_wayland: bool, initial_watch_local: bool, on_change: F) -> Result<Self>
    where
        F: FnMut(String) + Send + 'static,
    {
        Self::spawn_with_x11_display(prefer_wayland, initial_watch_local, None, on_change)
    }

    pub(super) fn spawn_with_x11_display<F>(
        prefer_wayland: bool,
        initial_watch_local: bool,
        x11_display: Option<String>,
        on_change: F,
    ) -> Result<Self>
    where
        F: FnMut(String) + Send + 'static,
    {
        let wake = Arc::new(EventFd::new()?);
        let shutdown = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<WorkerCommand>(32);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<&'static str>>(1);
        let worker_wake = wake.clone();
        let worker_shutdown = shutdown.clone();
        let thread = thread::Builder::new()
            .name("clipboard-sync".into())
            .spawn(move || {
                let backend = match DesktopClipboard::open_with_x11_display(
                    prefer_wayland,
                    initial_watch_local,
                    x11_display.as_deref(),
                ) {
                    Ok(b) => {
                        let _ = ready_tx.send(Ok(b.name()));
                        b
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                run_worker_loop(backend, cmd_rx, worker_wake, worker_shutdown, on_change);
            })?;
        let backend_name = match ready_rx.recv() {
            Ok(Ok(name)) => name,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                bail!("clipboard worker exited during initialization");
            }
        };
        Ok(Self {
            backend_name,
            cmd_tx: Some(cmd_tx),
            wake,
            shutdown,
            thread: Some(thread),
        })
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend_name
    }

    /// Claim the desktop `CLIPBOARD` selection and serve `text` to local paste requests.
    pub fn set_text(&self, text: String) {
        if let Some(tx) = &self.cmd_tx
            && tx.try_send(WorkerCommand::SetText(text)).is_ok()
        {
            self.wake.signal();
        }
    }

    /// Enable or disable watching external desktop clipboard changes.
    pub fn set_watch_local(&self, enabled: bool) {
        if let Some(tx) = &self.cmd_tx
            && tx.try_send(WorkerCommand::SetWatchLocal(enabled)).is_ok()
        {
            self.wake.signal();
        }
    }

    /// Read the current desktop clipboard text once (used only for explicit one-shot send).
    pub fn read_once(&self, timeout: Duration) -> Result<Option<String>> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .as_ref()
            .context("clipboard worker unavailable")?
            .send(WorkerCommand::ReadOnce(tx))
            .context("clipboard worker unavailable")?;
        self.wake.signal();
        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(_) => bail!("timed out reading local clipboard"),
        }
    }
}

impl Drop for ClipboardWorker {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.try_send(WorkerCommand::Shutdown);
        }
        self.wake.signal();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_worker_loop<F>(
    mut backend: DesktopClipboard,
    cmd_rx: mpsc::Receiver<WorkerCommand>,
    wake: Arc<EventFd>,
    shutdown_flag: Arc<AtomicBool>,
    mut on_change: F,
) where
    F: FnMut(String),
{
    loop {
        if shutdown_flag.load(Ordering::Acquire) {
            break;
        }
        let poll_timeout_ms = backend.poll_timeout_ms();
        let mut pfds = [
            libc::pollfd {
                fd: backend.fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.raw(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, poll_timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if (pfds[1].revents & libc::POLLIN) != 0 {
            wake.drain();
        }
        if shutdown_flag.load(Ordering::Acquire) {
            break;
        }
        let mut shutdown = false;
        loop {
            match cmd_rx.try_recv() {
                Ok(WorkerCommand::SetText(text)) => {
                    let _ = backend.set_text(text);
                }
                Ok(WorkerCommand::SetWatchLocal(enabled)) => {
                    backend.set_watch_local(enabled);
                }
                Ok(WorkerCommand::ReadOnce(reply)) => {
                    let res = backend.read_text();
                    let _ = reply.send(res);
                }
                Ok(WorkerCommand::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                    shutdown = true;
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        if shutdown {
            break;
        }
        if (pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            break;
        }
        match backend.process_events(&mut on_change) {
            Ok(()) => (),
            Err(_) => break,
        }
    }
}

enum DesktopClipboard {
    X11(X11Clipboard),
    Wayland(WaylandClipboard),
}

impl DesktopClipboard {
    fn open_with_x11_display(
        prefer_wayland: bool,
        watch_local: bool,
        x11_display: Option<&str>,
    ) -> Result<Self> {
        if prefer_wayland {
            match WaylandClipboard::open(watch_local) {
                Ok(wl) => return Ok(Self::Wayland(wl)),
                Err(wl_err) => {
                    let has_display = x11_display.is_some()
                        || std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
                    if has_display
                        && let Ok(x11) = X11Clipboard::open_named(x11_display, watch_local)
                    {
                        return Ok(Self::X11(x11));
                    }
                    return Err(wl_err);
                }
            }
        }
        Ok(Self::X11(X11Clipboard::open_named(x11_display, watch_local)?))
    }

    fn name(&self) -> &'static str {
        match self {
            Self::X11(x) => {
                if x.xfixes_event_base.is_some() {
                    "X11 (XFixes)"
                } else {
                    "X11"
                }
            }
            Self::Wayland(w) => w.protocol.name(),
        }
    }

    fn fd(&self) -> RawFd {
        match self {
            Self::X11(x) => x.fd(),
            Self::Wayland(w) => w.fd(),
        }
    }

    fn poll_timeout_ms(&self) -> c_int {
        match self {
            Self::X11(x) => {
                if x.watch_local && x.xfixes_event_base.is_none() {
                    250
                } else {
                    1000
                }
            }
            Self::Wayland(_) => 1000,
        }
    }

    fn set_text(&mut self, text: String) -> Result<()> {
        match self {
            Self::X11(x) => x.set_text(text),
            Self::Wayland(w) => w.set_text(text),
        }
    }

    fn set_watch_local(&mut self, enabled: bool) {
        match self {
            Self::X11(x) => x.set_watch_local(enabled),
            Self::Wayland(w) => w.set_watch_local(enabled),
        }
    }

    fn read_text(&mut self) -> Result<Option<String>> {
        match self {
            Self::X11(x) => x.read_text(),
            Self::Wayland(w) => w.read_text(),
        }
    }

    fn process_events<F: FnMut(String)>(&mut self, on_change: &mut F) -> Result<()> {
        match self {
            Self::X11(x) => x.process_events(on_change),
            Self::Wayland(w) => w.process_events(on_change),
        }
    }
}

// ============================================================================
// Native X11 CLIPBOARD backend (x11-dl + dynamic libXfixes)
// ============================================================================

const XFIXES_SET_SELECTION_OWNER_NOTIFY_MASK: c_ulong = 1 << 0;

#[repr(C)]
struct XFixesSelectionNotifyEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: xlib::Bool,
    display: *mut xlib::Display,
    window: xlib::Window,
    subtype: c_int,
    owner: xlib::Window,
    selection: xlib::Atom,
    timestamp: xlib::Time,
    selection_timestamp: xlib::Time,
}

type FnXFixesQueryExtension =
    unsafe extern "C" fn(*mut xlib::Display, *mut c_int, *mut c_int) -> xlib::Bool;
type FnXFixesSelectSelectionInput =
    unsafe extern "C" fn(*mut xlib::Display, xlib::Window, xlib::Atom, c_ulong);

struct XFixesSelApi {
    _lib: *mut c_void,
    query_extension: FnXFixesQueryExtension,
    select_selection_input: FnXFixesSelectSelectionInput,
}

unsafe impl Send for XFixesSelApi {}
unsafe impl Sync for XFixesSelApi {}

static XFIXES_SEL: OnceLock<Option<XFixesSelApi>> = OnceLock::new();

fn xfixes_sel_api() -> Option<&'static XFixesSelApi> {
    XFIXES_SEL
        .get_or_init(|| unsafe {
            let lib = libc::dlopen(c"libXfixes.so.3".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            let lib = if lib.is_null() {
                libc::dlopen(c"libXfixes.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL)
            } else {
                lib
            };
            if lib.is_null() {
                return None;
            }
            let q = libc::dlsym(lib, c"XFixesQueryExtension".as_ptr());
            let s = libc::dlsym(lib, c"XFixesSelectSelectionInput".as_ptr());
            if q.is_null() || s.is_null() {
                libc::dlclose(lib);
                return None;
            }
            Some(XFixesSelApi {
                _lib: lib,
                query_extension: std::mem::transmute::<*mut c_void, FnXFixesQueryExtension>(q),
                select_selection_input: std::mem::transmute::<
                    *mut c_void,
                    FnXFixesSelectSelectionInput,
                >(s),
            })
        })
        .as_ref()
}

struct X11Clipboard {
    xlib: xlib::Xlib,
    display: *mut xlib::Display,
    root: xlib::Window,
    window: xlib::Window,
    atom_clipboard: xlib::Atom,
    atom_targets: xlib::Atom,
    atom_timestamp: xlib::Atom,
    atom_utf8_string: xlib::Atom,
    atom_text_plain_utf8: xlib::Atom,
    atom_text_plain: xlib::Atom,
    atom_string: xlib::Atom,
    atom_text: xlib::Atom,
    atom_incr: xlib::Atom,
    atom_transfer_prop: xlib::Atom,
    xfixes_event_base: Option<c_int>,
    watch_local: bool,
    last_polled_owner: xlib::Window,
    owned_text: Option<String>,
    owned_timestamp: xlib::Time,
    max_chunk_bytes: usize,
}

impl X11Clipboard {
    fn open_named(display_name: Option<&str>, watch_local: bool) -> Result<Self> {
        crate::x11::init()?;
        let xlib = xlib::Xlib::open().context("libX11 unavailable")?;
        let cname = display_name.map(CString::new).transpose()?;
        let display =
            unsafe { (xlib.XOpenDisplay)(cname.as_ref().map_or(ptr::null(), |s| s.as_ptr())) };
        ensure!(!display.is_null(), "cannot open X11 display for clipboard");
        let screen = unsafe { (xlib.XDefaultScreen)(display) };
        let root = unsafe { (xlib.XRootWindow)(display, screen) };
        let window = unsafe { (xlib.XCreateSimpleWindow)(display, root, 0, 0, 1, 1, 0, 0, 0) };
        ensure!(window != 0, "XCreateSimpleWindow failed for clipboard");
        unsafe {
            (xlib.XSelectInput)(display, window, xlib::PropertyChangeMask);
        }
        let intern = |name: &str| -> xlib::Atom {
            let c = CString::new(name).unwrap();
            unsafe { (xlib.XInternAtom)(display, c.as_ptr(), xlib::False) }
        };
        let atom_clipboard = intern("CLIPBOARD");
        let atom_targets = intern("TARGETS");
        let atom_timestamp = intern("TIMESTAMP");
        let atom_utf8_string = intern("UTF8_STRING");
        let atom_text_plain_utf8 = intern("text/plain;charset=utf-8");
        let atom_text_plain = intern("text/plain");
        let atom_string = xlib::XA_STRING;
        let atom_text = intern("TEXT");
        let atom_incr = intern("INCR");
        let atom_transfer_prop = intern("IROH_VIEW_CLIPBOARD_PROP");

        let xfixes_event_base = xfixes_sel_api().and_then(|api| {
            let _xext = crate::x11::lock_xext();
            let mut event_base: c_int = 0;
            let mut error_base: c_int = 0;
            let ok = unsafe { (api.query_extension)(display, &mut event_base, &mut error_base) };
            (ok != 0).then_some(event_base)
        });

        let ext_max = unsafe { (xlib.XExtendedMaxRequestSize)(display) };
        let max_req = if ext_max > 0 {
            ext_max as usize
        } else {
            unsafe { (xlib.XMaxRequestSize)(display) }.max(4096) as usize
        };
        let max_chunk_bytes = (max_req.saturating_mul(4)).saturating_sub(1024).max(16_384);
        let last_polled_owner = unsafe { (xlib.XGetSelectionOwner)(display, atom_clipboard) };

        let mut this = Self {
            xlib,
            display,
            root,
            window,
            atom_clipboard,
            atom_targets,
            atom_timestamp,
            atom_utf8_string,
            atom_text_plain_utf8,
            atom_text_plain,
            atom_string,
            atom_text,
            atom_incr,
            atom_transfer_prop,
            xfixes_event_base,
            watch_local: false,
            last_polled_owner,
            owned_text: None,
            owned_timestamp: xlib::CurrentTime,
            max_chunk_bytes,
        };
        if watch_local {
            this.set_watch_local(true);
        }
        unsafe { (this.xlib.XFlush)(this.display) };
        Ok(this)
    }

    fn fd(&self) -> RawFd {
        unsafe { (self.xlib.XConnectionNumber)(self.display) }
    }

    fn set_watch_local(&mut self, enabled: bool) {
        self.watch_local = enabled;
        // Always record the current owner so enabling watch never retroactively sends
        // pre-existing clipboard contents.
        self.last_polled_owner = unsafe { (self.xlib.XGetSelectionOwner)(self.display, self.atom_clipboard) };
        if self.xfixes_event_base.is_some()
            && let Some(api) = xfixes_sel_api()
        {
            let mask = if enabled {
                XFIXES_SET_SELECTION_OWNER_NOTIFY_MASK
            } else {
                0
            };
            let _xext = crate::x11::lock_xext();
            unsafe {
                (api.select_selection_input)(self.display, self.root, self.atom_clipboard, mask);
                (self.xlib.XFlush)(self.display);
            }
        }
    }

    fn query_server_timestamp(&mut self) -> xlib::Time {
        unsafe {
            (self.xlib.XChangeProperty)(
                self.display,
                self.window,
                self.atom_transfer_prop,
                xlib::XA_STRING,
                8,
                xlib::PropModeAppend,
                ptr::null(),
                0,
            );
            (self.xlib.XFlush)(self.display);
        }
        let deadline = Instant::now() + Duration::from_millis(100);
        let mut deferred = Vec::new();
        let mut result = xlib::CurrentTime;
        while Instant::now() < deadline {
            while unsafe { (self.xlib.XPending)(self.display) } > 0 {
                let mut ev: xlib::XEvent = unsafe { std::mem::zeroed() };
                unsafe { (self.xlib.XNextEvent)(self.display, &mut ev) };
                if ev.get_type() == xlib::PropertyNotify {
                    let prop = unsafe { ev.property };
                    if prop.window == self.window && prop.atom == self.atom_transfer_prop {
                        result = prop.time;
                        break;
                    }
                }
                deferred.push(ev);
            }
            if result != xlib::CurrentTime {
                break;
            }
            self.wait_x_fd(10);
        }
        for mut ev in deferred.into_iter().rev() {
            unsafe { (self.xlib.XPutBackEvent)(self.display, &mut ev) };
        }
        result
    }

    fn set_text(&mut self, text: String) -> Result<()> {
        let ts = self.query_server_timestamp();
        self.owned_text = Some(text);
        self.owned_timestamp = ts;
        unsafe {
            (self.xlib.XSetSelectionOwner)(self.display, self.atom_clipboard, self.window, ts);
            (self.xlib.XFlush)(self.display);
            let owner = (self.xlib.XGetSelectionOwner)(self.display, self.atom_clipboard);
            self.last_polled_owner = owner;
            ensure!(owner == self.window, "failed to claim X11 CLIPBOARD ownership");
        }
        Ok(())
    }

    fn handle_selection_request(&self, req: xlib::XSelectionRequestEvent) {
        let prop = if req.property == 0 {
            req.target
        } else {
            req.property
        };
        let mut reply_prop = 0;
        if req.selection == self.atom_clipboard
            && let Some(text) = &self.owned_text
        {
            if req.target == self.atom_targets {
                let targets: [xlib::Atom; 7] = [
                    self.atom_targets,
                    self.atom_timestamp,
                    self.atom_utf8_string,
                    self.atom_text_plain_utf8,
                    self.atom_text_plain,
                    self.atom_string,
                    self.atom_text,
                ];
                unsafe {
                    (self.xlib.XChangeProperty)(
                        self.display,
                        req.requestor,
                        prop,
                        xlib::XA_ATOM,
                        32,
                        xlib::PropModeReplace,
                        targets.as_ptr().cast(),
                        targets.len() as c_int,
                    );
                }
                reply_prop = prop;
            } else if req.target == self.atom_timestamp {
                let ts: c_ulong = self.owned_timestamp;
                unsafe {
                    (self.xlib.XChangeProperty)(
                        self.display,
                        req.requestor,
                        prop,
                        xlib::XA_INTEGER,
                        32,
                        xlib::PropModeReplace,
                        (&ts as *const c_ulong).cast(),
                        1,
                    );
                }
                reply_prop = prop;
            } else if req.target == self.atom_utf8_string
                || req.target == self.atom_text_plain_utf8
                || req.target == self.atom_text_plain
                || req.target == self.atom_string
                || req.target == self.atom_text
            {
                let bytes = text.as_bytes();
                if bytes.len() <= self.max_chunk_bytes {
                    let prop_type = if req.target == self.atom_text {
                        self.atom_utf8_string
                    } else {
                        req.target
                    };
                    unsafe {
                        (self.xlib.XChangeProperty)(
                            self.display,
                            req.requestor,
                            prop,
                            prop_type,
                            8,
                            xlib::PropModeReplace,
                            bytes.as_ptr(),
                            bytes.len() as c_int,
                        );
                    }
                    reply_prop = prop;
                }
            }
        }
        let mut notify: xlib::XEvent = unsafe { std::mem::zeroed() };
        notify.selection = xlib::XSelectionEvent {
            type_: xlib::SelectionNotify,
            serial: 0,
            send_event: xlib::True,
            display: req.display,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: reply_prop,
            time: req.time,
        };
        unsafe {
            (self.xlib.XSendEvent)(
                self.display,
                req.requestor,
                xlib::False,
                0,
                &mut notify,
            );
            (self.xlib.XFlush)(self.display);
        }
    }

    fn wait_x_fd(&self, timeout_ms: c_int) -> bool {
        let mut pfd = libc::pollfd {
            fd: self.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut pfd, 1, timeout_ms) > 0 }
    }

    fn read_target(&mut self, target: xlib::Atom) -> Result<Option<Vec<u8>>> {
        unsafe {
            (self.xlib.XDeleteProperty)(self.display, self.window, self.atom_transfer_prop);
            (self.xlib.XConvertSelection)(
                self.display,
                self.atom_clipboard,
                target,
                self.atom_transfer_prop,
                self.window,
                xlib::CurrentTime,
            );
            (self.xlib.XFlush)(self.display);
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut notified_prop: Option<xlib::Atom> = None;
        while Instant::now() < deadline {
            while unsafe { (self.xlib.XPending)(self.display) } > 0 {
                let mut ev: xlib::XEvent = unsafe { std::mem::zeroed() };
                unsafe { (self.xlib.XNextEvent)(self.display, &mut ev) };
                match ev.get_type() {
                    xlib::SelectionRequest => {
                        self.handle_selection_request(unsafe { ev.selection_request });
                    }
                    xlib::SelectionClear => {
                        let clear = unsafe { ev.selection_clear };
                        if clear.selection == self.atom_clipboard {
                            self.owned_text = None;
                        }
                    }
                    xlib::SelectionNotify => {
                        let sel = unsafe { ev.selection };
                        if sel.requestor == self.window
                            && sel.selection == self.atom_clipboard
                            && sel.target == target
                        {
                            notified_prop = Some(sel.property);
                            break;
                        }
                    }
                    _ => (),
                }
            }
            if notified_prop.is_some() {
                break;
            }
            self.wait_x_fd(15);
        }
        let Some(prop) = notified_prop else {
            return Ok(None);
        };
        if prop == 0 {
            return Ok(None);
        }
        let (actual_type, bytes) = self.read_property_bytes(prop)?;
        if actual_type == self.atom_incr {
            let mut acc = Vec::new();
            let incr_deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < incr_deadline {
                let mut got_chunk = false;
                while unsafe { (self.xlib.XPending)(self.display) } > 0 {
                    let mut ev: xlib::XEvent = unsafe { std::mem::zeroed() };
                    unsafe { (self.xlib.XNextEvent)(self.display, &mut ev) };
                    match ev.get_type() {
                        xlib::SelectionRequest => {
                            self.handle_selection_request(unsafe { ev.selection_request });
                        }
                        xlib::PropertyNotify => {
                            let pn = unsafe { ev.property };
                            if pn.window == self.window
                                && pn.atom == prop
                                && pn.state == xlib::PropertyNewValue
                            {
                                let (_, chunk) = self.read_property_bytes(prop)?;
                                if chunk.is_empty() {
                                    return Ok(Some(acc));
                                }
                                if acc.len().saturating_add(chunk.len()) > MAX_CLIPBOARD_BYTES + 1 {
                                    acc.truncate(MAX_CLIPBOARD_BYTES + 1);
                                    return Ok(Some(acc));
                                }
                                acc.extend_from_slice(&chunk);
                                got_chunk = true;
                            }
                        }
                        _ => (),
                    }
                }
                if !got_chunk {
                    self.wait_x_fd(20);
                }
            }
            return Ok((!acc.is_empty()).then_some(acc));
        }
        Ok(Some(bytes))
    }

    fn read_property_bytes(&self, prop: xlib::Atom) -> Result<(xlib::Atom, Vec<u8>)> {
        let mut actual_type: xlib::Atom = 0;
        let mut actual_format: c_int = 0;
        let mut nitems: c_ulong = 0;
        let mut bytes_after: c_ulong = 0;
        let mut data: *mut c_uchar = ptr::null_mut();
        let long_len = ((MAX_CLIPBOARD_BYTES + 4096) / 4) as libc::c_long;
        let rc = unsafe {
            (self.xlib.XGetWindowProperty)(
                self.display,
                self.window,
                prop,
                0,
                long_len,
                xlib::True,
                xlib::AnyPropertyType as xlib::Atom,
                &mut actual_type,
                &mut actual_format,
                &mut nitems,
                &mut bytes_after,
                &mut data,
            )
        };
        if rc != 0 || data.is_null() {
            return Ok((actual_type, Vec::new()));
        }
        let out = if actual_format == 8 {
            let slice = unsafe { std::slice::from_raw_parts(data, nitems as usize) };
            slice.to_vec()
        } else {
            Vec::new()
        };
        unsafe { (self.xlib.XFree)(data.cast()) };
        // If truncated past our cap, signal oversize to caller without allocating unbounded memory.
        if bytes_after > 0 && actual_type != self.atom_incr {
            let mut oversized = out;
            oversized.resize(MAX_CLIPBOARD_BYTES + 1, b' ');
            return Ok((actual_type, oversized));
        }
        Ok((actual_type, out))
    }

    fn read_text(&mut self) -> Result<Option<String>> {
        let owner = unsafe { (self.xlib.XGetSelectionOwner)(self.display, self.atom_clipboard) };
        if owner == 0 {
            return Ok(None);
        }
        if owner == self.window {
            return Ok(self.owned_text.clone());
        }
        if let Some(bytes) = self.read_target(self.atom_utf8_string)? {
            if let Ok(text) = String::from_utf8(bytes) {
                return Ok(Some(text));
            }
            return Ok(None);
        }
        if let Some(bytes) = self.read_target(self.atom_string)? {
            let text: String = bytes.into_iter().map(char::from).collect();
            return Ok(Some(text));
        }
        Ok(None)
    }

    fn process_events<F: FnMut(String)>(&mut self, on_change: &mut F) -> Result<()> {
        let mut selection_changed = false;
        while unsafe { (self.xlib.XPending)(self.display) } > 0 {
            let mut ev: xlib::XEvent = unsafe { std::mem::zeroed() };
            unsafe { (self.xlib.XNextEvent)(self.display, &mut ev) };
            let ev_type = ev.get_type();
            if ev_type == xlib::SelectionRequest {
                self.handle_selection_request(unsafe { ev.selection_request });
            } else if ev_type == xlib::SelectionClear {
                let clear = unsafe { ev.selection_clear };
                if clear.selection == self.atom_clipboard {
                    self.owned_text = None;
                }
            } else if self.xfixes_event_base == Some(ev_type) {
                let xev = unsafe { &*(&ev as *const xlib::XEvent).cast::<XFixesSelectionNotifyEvent>() };
                if self.watch_local
                    && xev.selection == self.atom_clipboard
                    && xev.owner != 0
                    && xev.owner != self.window
                {
                    selection_changed = true;
                }
            }
        }
        if self.watch_local && self.xfixes_event_base.is_none() {
            let owner = unsafe { (self.xlib.XGetSelectionOwner)(self.display, self.atom_clipboard) };
            if owner != self.last_polled_owner {
                self.last_polled_owner = owner;
                if owner != 0 && owner != self.window {
                    selection_changed = true;
                }
            }
        }
        // Only read the local clipboard when `watch_local` is enabled!
        if selection_changed && self.watch_local {
            if let Ok(Some(text)) = self.read_text() {
                on_change(text);
            }
        }
        Ok(())
    }
}

impl Drop for X11Clipboard {
    fn drop(&mut self) {
        unsafe {
            if self.window != 0 {
                (self.xlib.XDestroyWindow)(self.display, self.window);
            }
            if !self.display.is_null() {
                let _xext = crate::x11::lock_xext();
                (self.xlib.XCloseDisplay)(self.display);
            }
        }
    }
}

// ============================================================================
// Native Wayland data-control clipboard backend
// Supports `ext_data_control_manager_v1` and `zwlr_data_control_manager_v1`.
// ============================================================================

const WL_DISPLAY_ID: u32 = 1;
const WL_DISPLAY_SYNC: u16 = 0;
const WL_DISPLAY_GET_REGISTRY: u16 = 1;
const WL_DISPLAY_EVENT_ERROR: u16 = 0;
const WL_DISPLAY_EVENT_DELETE_ID: u16 = 1;
const WL_REGISTRY_BIND: u16 = 0;
const WL_REGISTRY_EVENT_GLOBAL: u16 = 0;
const WL_CALLBACK_EVENT_DONE: u16 = 0;

// Common opcodes for ext_data_control_v1 and zwlr_data_control_v1
const DC_MGR_CREATE_DATA_SOURCE: u16 = 0;
const DC_MGR_GET_DATA_DEVICE: u16 = 1;
const DC_MGR_DESTROY: u16 = 2;

const DC_DEV_SET_SELECTION: u16 = 0;
const DC_DEV_EVENT_DATA_OFFER: u16 = 0;
const DC_DEV_EVENT_SELECTION: u16 = 1;
const DC_DEV_EVENT_FINISHED: u16 = 2;
const DC_DEV_EVENT_PRIMARY_SELECTION: u16 = 3;

const DC_SRC_OFFER: u16 = 0;
const DC_SRC_DESTROY: u16 = 1;
const DC_SRC_EVENT_SEND: u16 = 0;
const DC_SRC_EVENT_CANCELLED: u16 = 1;

const DC_OFFER_RECEIVE: u16 = 0;
const DC_OFFER_DESTROY: u16 = 1;
const DC_OFFER_EVENT_OFFER: u16 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaylandDataControlProto {
    Ext,
    Wlr,
}

impl WaylandDataControlProto {
    fn name(self) -> &'static str {
        match self {
            Self::Ext => "Wayland (ext-data-control)",
            Self::Wlr => "Wayland (wlr-data-control)",
        }
    }

    fn device_destroy_opcode(self) -> u16 {
        match self {
            // ext_data_control_device_v1: set_selection=0, set_primary_selection=1, destroy=2
            Self::Ext => 2,
            // zwlr_data_control_device_v1: set_selection=0, destroy=1, set_primary_selection=2
            Self::Wlr => 1,
        }
    }
}

struct WlBuf {
    bytes: Vec<u8>,
}

impl WlBuf {
    fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    fn u32(&mut self, v: u32) {
        self.bytes.extend_from_slice(&v.to_ne_bytes());
    }

    fn string(&mut self, s: &str) {
        let len = (s.len() + 1) as u32;
        self.u32(len);
        self.bytes.extend_from_slice(s.as_bytes());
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
        Some(u32::from_ne_bytes(slice.try_into().unwrap()))
    }

    fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        if len == 0 {
            return Some(String::new());
        }
        let padded = (len + 3) & !3;
        let slice = self.data.get(self.pos..self.pos + padded)?;
        self.pos += padded;
        let raw = &slice[..len.saturating_sub(1)];
        Some(String::from_utf8_lossy(raw).into_owned())
    }
}

struct WlWire {
    stream: UnixStream,
    next_id: u32,
    rx_bytes: VecDeque<u8>,
    rx_fds: VecDeque<OwnedFd>,
}

impl WlWire {
    fn connect() -> Result<Self> {
        let display = std::env::var_os("WAYLAND_DISPLAY")
            .filter(|v| !v.is_empty())
            .context("WAYLAND_DISPLAY not set")?;
        let path = PathBuf::from(&display);
        let socket_path = if path.is_absolute() {
            path
        } else {
            let runtime = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| !v.is_empty())
                .context("XDG_RUNTIME_DIR not set")?;
            PathBuf::from(runtime).join(path)
        };
        let stream = UnixStream::connect(&socket_path)
            .with_context(|| format!("failed to connect to Wayland socket {}", socket_path.display()))?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            next_id: 2,
            rx_bytes: VecDeque::new(),
            rx_fds: VecDeque::new(),
        })
    }

    fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn send(&mut self, obj_id: u32, opcode: u16, payload: &[u8]) -> Result<()> {
        let total = 8 + payload.len();
        ensure!(total <= u16::MAX as usize && total.is_multiple_of(4), "invalid Wayland frame size");
        let mut frame = Vec::with_capacity(total);
        frame.extend_from_slice(&obj_id.to_ne_bytes());
        let word1 = ((total as u32) << 16) | u32::from(opcode);
        frame.extend_from_slice(&word1.to_ne_bytes());
        frame.extend_from_slice(payload);
        self.send_raw_all(&frame, None)
    }

    fn send_with_fd(&mut self, obj_id: u32, opcode: u16, payload: &[u8], fd: RawFd) -> Result<()> {
        let total = 8 + payload.len();
        ensure!(total <= u16::MAX as usize && total.is_multiple_of(4), "invalid Wayland frame size");
        let mut frame = Vec::with_capacity(total);
        frame.extend_from_slice(&obj_id.to_ne_bytes());
        let word1 = ((total as u32) << 16) | u32::from(opcode);
        frame.extend_from_slice(&word1.to_ne_bytes());
        frame.extend_from_slice(payload);
        self.send_raw_all(&frame, Some(fd))
    }

    fn send_raw_all(&mut self, mut buf: &[u8], mut attach_fd: Option<RawFd>) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !buf.is_empty() {
            let mut iov = libc::iovec {
                iov_base: buf.as_ptr() as *mut c_void,
                iov_len: buf.len(),
            };
            let mut cmsg_buf = [0u8; 64];
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            if let Some(fd) = attach_fd {
                let cmsg_space =
                    unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
                msg.msg_control = cmsg_buf.as_mut_ptr().cast();
                msg.msg_controllen = cmsg_space;
                unsafe {
                    let cmsg = libc::CMSG_FIRSTHDR(&msg);
                    ensure!(!cmsg.is_null(), "CMSG_FIRSTHDR returned null");
                    (*cmsg).cmsg_level = libc::SOL_SOCKET;
                    (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                    (*cmsg).cmsg_len =
                        libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize;
                    ptr::copy_nonoverlapping(
                        (&fd as *const RawFd).cast::<u8>(),
                        libc::CMSG_DATA(cmsg),
                        std::mem::size_of::<RawFd>(),
                    );
                }
            }
            let n = unsafe { libc::sendmsg(self.fd(), &msg, libc::MSG_NOSIGNAL) };
            if n > 0 {
                buf = &buf[n as usize..];
                attach_fd = None;
                continue;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == std::io::ErrorKind::WouldBlock {
                ensure!(Instant::now() < deadline, "Wayland socket write timed out");
                let mut pfd = libc::pollfd {
                    fd: self.fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                unsafe {
                    let _ = libc::poll(&mut pfd, 1, 20);
                }
                continue;
            }
            return Err(err.into());
        }
        Ok(())
    }

    fn read_socket_nonblocking(&mut self) -> Result<bool> {
        let mut read_any = false;
        let mut data_buf = [0u8; 4096];
        let mut cmsg_buf = [0u8; 512];
        loop {
            let mut iov = libc::iovec {
                iov_base: data_buf.as_mut_ptr().cast(),
                iov_len: data_buf.len(),
            };
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cmsg_buf.as_mut_ptr().cast();
            msg.msg_controllen = cmsg_buf.len();
            let n = unsafe { libc::recvmsg(self.fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
            if n == 0 {
                if !read_any {
                    bail!("Wayland compositor closed connection");
                }
                break;
            }
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    break;
                }
                return Err(err.into());
            }
            read_any = true;
            self.rx_bytes.extend(&data_buf[..n as usize]);
            unsafe {
                let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
                while !cmsg.is_null() {
                    if (*cmsg).cmsg_level == libc::SOL_SOCKET
                        && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                    {
                        let hdr_len = libc::CMSG_LEN(0) as usize;
                        let data_len = (*cmsg).cmsg_len.saturating_sub(hdr_len);
                        let count = data_len / std::mem::size_of::<RawFd>();
                        let ptr = libc::CMSG_DATA(cmsg);
                        for i in 0..count {
                            let mut raw_fd: RawFd = -1;
                            ptr::copy_nonoverlapping(
                                ptr.add(i * std::mem::size_of::<RawFd>()),
                                (&mut raw_fd as *mut RawFd).cast::<u8>(),
                                std::mem::size_of::<RawFd>(),
                            );
                            if raw_fd >= 0 {
                                self.rx_fds.push_back(OwnedFd::from_raw_fd(raw_fd));
                            }
                        }
                    }
                    cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
                }
            }
        }
        Ok(read_any)
    }

    fn pop_event(&mut self) -> Result<Option<(u32, u16, Vec<u8>)>> {
        if self.rx_bytes.len() < 8 {
            return Ok(None);
        }
        let mut hdr = [0u8; 8];
        for (i, slot) in hdr.iter_mut().enumerate() {
            *slot = self.rx_bytes[i];
        }
        let obj = u32::from_ne_bytes(hdr[0..4].try_into().unwrap());
        let word1 = u32::from_ne_bytes(hdr[4..8].try_into().unwrap());
        let size = (word1 >> 16) as usize;
        let op = (word1 & 0xffff) as u16;
        ensure!(size >= 8 && size.is_multiple_of(4), "corrupt Wayland event header");
        if self.rx_bytes.len() < size {
            return Ok(None);
        }
        self.rx_bytes.drain(..8);
        let body: Vec<u8> = self.rx_bytes.drain(..size - 8).collect();
        Ok(Some((obj, op, body)))
    }

    fn take_fd(&mut self) -> Option<OwnedFd> {
        self.rx_fds.pop_front()
    }

    fn roundtrip(&mut self, mut on_event: impl FnMut(&mut VecDeque<OwnedFd>, u32, u16, &[u8])) -> Result<()> {
        let cb_id = self.alloc_id();
        let mut p = WlBuf::new();
        p.u32(cb_id);
        self.send(WL_DISPLAY_ID, WL_DISPLAY_SYNC, &p.bytes)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            while let Some((obj, op, body)) = self.pop_event()? {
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
                on_event(&mut self.rx_fds, obj, op, &body);
            }
            ensure!(Instant::now() < deadline, "Wayland roundtrip timed out");
            let mut pfd = libc::pollfd {
                fd: self.fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe {
                let _ = libc::poll(&mut pfd, 1, 50);
            }
            self.read_socket_nonblocking()?;
        }
    }
}

struct WaylandClipboard {
    wire: WlWire,
    protocol: WaylandDataControlProto,
    mgr_id: u32,
    device_id: u32,
    watch_local: bool,
    pending_offers: HashMap<u32, Vec<String>>,
    current_offer: Option<(u32, Vec<String>)>,
    active_source: Option<(u32, String)>,
    deferred_events: VecDeque<(u32, u16, Vec<u8>)>,
    skip_next_own_selection: bool,
    finished: bool,
}

impl WaylandClipboard {
    fn open(watch_local: bool) -> Result<Self> {
        let mut wire = WlWire::connect()?;
        let reg_id = wire.alloc_id();
        let mut p = WlBuf::new();
        p.u32(reg_id);
        wire.send(WL_DISPLAY_ID, WL_DISPLAY_GET_REGISTRY, &p.bytes)?;

        let mut seat: Option<(u32, u32)> = None;
        let mut ext_mgr: Option<(u32, u32)> = None;
        let mut wlr_mgr: Option<(u32, u32)> = None;
        wire.roundtrip(|_, obj, op, body| {
            if obj == reg_id && op == WL_REGISTRY_EVENT_GLOBAL {
                let mut r = WlReader::new(body);
                if let (Some(name), Some(iface), Some(ver)) = (r.u32(), r.string(), r.u32()) {
                    match iface.as_str() {
                        "wl_seat" if seat.is_none() => seat = Some((name, ver.min(1))),
                        "ext_data_control_manager_v1" => ext_mgr = Some((name, ver.min(1))),
                        "zwlr_data_control_manager_v1" => wlr_mgr = Some((name, ver.min(2))),
                        _ => (),
                    }
                }
            }
        })?;

        let (seat_name, seat_ver) = seat.context("Wayland compositor has no wl_seat")?;
        let (protocol, mgr_iface, mgr_name, mgr_ver) = if let Some((name, ver)) = ext_mgr {
            (
                WaylandDataControlProto::Ext,
                "ext_data_control_manager_v1",
                name,
                ver,
            )
        } else if let Some((name, ver)) = wlr_mgr {
            (
                WaylandDataControlProto::Wlr,
                "zwlr_data_control_manager_v1",
                name,
                ver,
            )
        } else {
            bail!(
                "Wayland compositor lacks ext_data_control_manager_v1 / zwlr_data_control_manager_v1"
            );
        };

        let seat_id = wire.alloc_id();
        let mut bind_seat = WlBuf::new();
        bind_seat.u32(seat_name);
        bind_seat.string("wl_seat");
        bind_seat.u32(seat_ver);
        bind_seat.u32(seat_id);
        wire.send(reg_id, WL_REGISTRY_BIND, &bind_seat.bytes)?;

        let mgr_id = wire.alloc_id();
        let mut bind_mgr = WlBuf::new();
        bind_mgr.u32(mgr_name);
        bind_mgr.string(mgr_iface);
        bind_mgr.u32(mgr_ver);
        bind_mgr.u32(mgr_id);
        wire.send(reg_id, WL_REGISTRY_BIND, &bind_mgr.bytes)?;

        let device_id = wire.alloc_id();
        let mut get_dev = WlBuf::new();
        get_dev.u32(device_id);
        get_dev.u32(seat_id);
        wire.send(mgr_id, DC_MGR_GET_DATA_DEVICE, &get_dev.bytes)?;

        let mut this = Self {
            wire,
            protocol,
            mgr_id,
            device_id,
            watch_local: false,
            pending_offers: HashMap::new(),
            current_offer: None,
            active_source: None,
            deferred_events: VecDeque::new(),
            skip_next_own_selection: false,
            finished: false,
        };
        // Complete initial roundtrip with `watch_local = false` so the pre-existing clipboard
        // offer advertised on bind is tracked without ever reading or leaking it!
        let mut initial_events = Vec::new();
        this.wire.roundtrip(|_, obj, op, body| {
            initial_events.push((obj, op, body.to_vec()));
        })?;
        for (obj, op, body) in initial_events {
            let _ = this.handle_event(obj, op, &body, &mut |_| {});
        }
        this.watch_local = watch_local;
        Ok(this)
    }

    fn fd(&self) -> RawFd {
        self.wire.fd()
    }

    fn set_watch_local(&mut self, enabled: bool) {
        self.watch_local = enabled;
    }

    fn destroy_offer(&mut self, offer_id: u32) {
        if offer_id != 0 {
            let _ = self.wire.send(offer_id, DC_OFFER_DESTROY, &[]);
        }
    }

    fn set_text(&mut self, text: String) -> Result<()> {
        if self.finished {
            bail!("Wayland data-control device finished");
        }
        let src_id = self.wire.alloc_id();
        let mut create = WlBuf::new();
        create.u32(src_id);
        self.wire.send(self.mgr_id, DC_MGR_CREATE_DATA_SOURCE, &create.bytes)?;
        for &mime in TEXT_MIME_PREFERENCE {
            let mut offer = WlBuf::new();
            offer.string(mime);
            self.wire.send(src_id, DC_SRC_OFFER, &offer.bytes)?;
        }
        let mut set = WlBuf::new();
        set.u32(src_id);
        self.wire.send(self.device_id, DC_DEV_SET_SELECTION, &set.bytes)?;
        if let Some((old_id, _)) = self.active_source.replace((src_id, text)) {
            let _ = self.wire.send(old_id, DC_SRC_DESTROY, &[]);
        }
        self.skip_next_own_selection = true;
        Ok(())
    }

    fn read_offer_text(&mut self, offer_id: u32, mime: &str) -> Result<Option<String>> {
        let mut fds = [0i32; 2];
        ensure!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == 0,
            "pipe2 failed"
        );
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        unsafe {
            let flags = libc::fcntl(read_fd.as_raw_fd(), libc::F_GETFL);
            if flags >= 0 {
                let _ = libc::fcntl(read_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
        let mut req = WlBuf::new();
        req.string(mime);
        self.wire
            .send_with_fd(offer_id, DC_OFFER_RECEIVE, &req.bytes, write_fd.as_raw_fd())?;
        drop(write_fd);

        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut file = std::fs::File::from(read_fd);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let mut pfds = [
                libc::pollfd {
                    fd: file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.wire.fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let timeout = remaining.as_millis().min(50) as c_int;
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            // Pump compositor events while reading so `source::send` can never deadlock,
            // deferring unrelated events so nothing is dropped.
            if (pfds[1].revents & libc::POLLIN) != 0 {
                let _ = self.wire.read_socket_nonblocking();
                while let Ok(Some((obj, op, body))) = self.wire.pop_event() {
                    if let Some((src_id, ref text)) = self.active_source
                        && obj == src_id
                        && op == DC_SRC_EVENT_SEND
                        && let Some(send_fd) = self.wire.take_fd()
                    {
                        write_fd_async(send_fd, text.as_bytes().to_vec());
                    } else {
                        self.deferred_events.push_back((obj, op, body));
                    }
                }
            }
            if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
                loop {
                    match file.read(&mut buf) {
                        Ok(0) => {
                            return Ok(String::from_utf8(out).ok());
                        }
                        Ok(n) => {
                            if out.len().saturating_add(n) > MAX_CLIPBOARD_BYTES + 1 {
                                out.resize(MAX_CLIPBOARD_BYTES + 1, b' ');
                                return Ok(String::from_utf8(out).ok());
                            }
                            out.extend_from_slice(&buf[..n]);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => return Ok(None),
                    }
                }
            }
        }
        Ok((!out.is_empty()).then(|| String::from_utf8(out).ok()).flatten())
    }

    fn read_text(&mut self) -> Result<Option<String>> {
        if let Some((_, ref text)) = self.active_source {
            return Ok(Some(text.clone()));
        }
        let Some((offer_id, ref mimes)) = self.current_offer else {
            return Ok(None);
        };
        let Some(mime) = select_text_mime(mimes) else {
            return Ok(None);
        };
        self.read_offer_text(offer_id, mime)
    }

    fn handle_event<F: FnMut(String)>(
        &mut self,
        obj: u32,
        op: u16,
        body: &[u8],
        on_change: &mut F,
    ) -> Result<()> {
        if obj == WL_DISPLAY_ID {
            if op == WL_DISPLAY_EVENT_ERROR {
                let mut r = WlReader::new(body);
                let err_obj = r.u32().unwrap_or(0);
                let code = r.u32().unwrap_or(0);
                let msg = r.string().unwrap_or_default();
                bail!("Wayland clipboard error on object {err_obj} (code {code}): {msg}");
            }
            return Ok(());
        }
        if obj == self.device_id {
            match op {
                DC_DEV_EVENT_DATA_OFFER => {
                    let mut r = WlReader::new(body);
                    if let Some(offer_id) = r.u32() {
                        self.pending_offers.insert(offer_id, Vec::new());
                    }
                }
                DC_DEV_EVENT_SELECTION => {
                    let mut r = WlReader::new(body);
                    let offer_id = r.u32().unwrap_or(0);
                    if let Some((old_id, _)) = self.current_offer.take() {
                        self.destroy_offer(old_id);
                    }
                    let mimes = if offer_id != 0 {
                        self.pending_offers.remove(&offer_id).unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    if offer_id != 0 {
                        self.current_offer = Some((offer_id, mimes));
                    }
                    if self.skip_next_own_selection {
                        self.skip_next_own_selection = false;
                        return Ok(());
                    }
                    // Only read external clipboard offers when `watch_local` is enabled!
                    if self.watch_local
                        && let Some((oid, ref offered)) = self.current_offer
                        && let Some(mime) = select_text_mime(offered)
                        && let Ok(Some(text)) = self.read_offer_text(oid, mime)
                    {
                        on_change(text);
                    }
                }
                DC_DEV_EVENT_PRIMARY_SELECTION => {
                    // Explicitly ignore primary selection (never sync middle-click highlights).
                    let mut r = WlReader::new(body);
                    let offer_id = r.u32().unwrap_or(0);
                    if offer_id != 0 {
                        self.pending_offers.remove(&offer_id);
                        self.destroy_offer(offer_id);
                    }
                }
                DC_DEV_EVENT_FINISHED => {
                    self.finished = true;
                    bail!("Wayland data-control device finished");
                }
                _ => (),
            }
            return Ok(());
        }
        if let Some(mimes) = self.pending_offers.get_mut(&obj) {
            if op == DC_OFFER_EVENT_OFFER {
                let mut r = WlReader::new(body);
                if let Some(mime) = r.string() {
                    mimes.push(mime);
                }
            }
            return Ok(());
        }
        if let Some((src_id, ref text)) = self.active_source
            && obj == src_id
        {
            match op {
                DC_SRC_EVENT_SEND => {
                    if let Some(fd) = self.wire.take_fd() {
                        write_fd_async(fd, text.as_bytes().to_vec());
                    }
                }
                DC_SRC_EVENT_CANCELLED => {
                    self.active_source = None;
                    let _ = self.wire.send(src_id, DC_SRC_DESTROY, &[]);
                }
                _ => (),
            }
        }
        Ok(())
    }

    fn process_events<F: FnMut(String)>(&mut self, on_change: &mut F) -> Result<()> {
        while let Some((obj, op, body)) = self.deferred_events.pop_front() {
            self.handle_event(obj, op, &body, on_change)?;
        }
        self.wire.read_socket_nonblocking()?;
        while let Some((obj, op, body)) = self.wire.pop_event()? {
            self.handle_event(obj, op, &body, on_change)?;
        }
        Ok(())
    }
}

impl Drop for WaylandClipboard {
    fn drop(&mut self) {
        if let Some((oid, _)) = self.current_offer.take() {
            let _ = self.wire.send(oid, DC_OFFER_DESTROY, &[]);
        }
        if let Some((sid, _)) = self.active_source.take() {
            let _ = self.wire.send(sid, DC_SRC_DESTROY, &[]);
        }
        let _ = self
            .wire
            .send(self.device_id, self.protocol.device_destroy_opcode(), &[]);
        let _ = self.wire.send(self.mgr_id, DC_MGR_DESTROY, &[]);
    }
}

fn write_fd_async(fd: OwnedFd, data: Vec<u8>) {
    // Write small payloads inline if non-blocking write succeeds immediately; spawn a tiny
    // short-lived thread for larger writes so slow pasting apps never stall the event loop.
    let _ = thread::Builder::new()
        .name("wl-clip-send".into())
        .spawn(move || {
            let mut file = std::fs::File::from(fd);
            let _ = file.write_all(&data);
        });
}
} // mod unix_clipboard

// ============================================================================
// Unit & Live Xvfb Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_remote_to_local_only_and_blocks_local_to_remote() {
        let gate = ClipboardSendGate::new();
        let mut ctrl = ClipboardController::new(true, true);

        assert_eq!(ctrl.direction(), ClipboardDirection::RemoteToLocalOnly);
        assert_eq!(ctrl.policy(), ClipboardPolicy::default());
        assert!(!ctrl.is_local_to_remote_enabled());
        assert!(!gate.is_continuous_enabled());

        // 1. Remote -> Local (guest -> host) works by default.
        let incoming = ClipboardText::new("copied-in-guest".into()).unwrap();
        assert_eq!(
            ctrl.on_remote_clipboard(incoming),
            Some("copied-in-guest".into())
        );

        // 2. Local -> Remote (host -> guest) MUST be blocked by default at BOTH controller & gate.
        assert!(
            ctrl.on_local_clipboard_change("super-secret-host-password".into())
                .is_none(),
            "default policy must never emit ClientMessage::Clipboard on local clipboard changes"
        );
        let forged = ClientMessage::Clipboard {
            text: ClipboardText::new("super-secret-host-password".into()).unwrap(),
        };
        assert!(
            !gate.allow_outbound_message(&forged),
            "wire-level ClipboardSendGate must drop outbound clipboard messages by default"
        );
        // Non-clipboard control messages still pass through the gate normally.
        assert!(gate.allow_outbound_message(&ClientMessage::Keyframe(1)));
    }

    #[test]
    fn opt_in_two_way_and_one_shot_enforce_gate_and_suppress_echoes() {
        let gate = ClipboardSendGate::new();
        let mut ctrl = ClipboardController::new(true, true);

        // One-shot send works even while continuous local->remote remains OFF.
        let (msg, bytes) = ctrl
            .prepare_one_shot_send(Some("one-shot-paste".into()), &gate)
            .unwrap();
        assert_eq!(bytes, "one-shot-paste".len());
        assert!(!ctrl.is_local_to_remote_enabled());
        assert!(!gate.is_continuous_enabled());
        assert!(gate.allow_outbound_message(&msg));
        // Second clipboard message MUST be blocked once the single one-shot permit is spent.
        assert!(!gate.allow_outbound_message(&msg));

        // Echo of what we just sent coming back from remote is suppressed.
        assert!(
            ctrl.on_remote_clipboard(ClipboardText::new("one-shot-paste".into()).unwrap())
                .is_none()
        );

        // Explicit per-session opt-in enables continuous local -> remote.
        assert!(ctrl.set_local_to_remote(true, &gate).unwrap());
        assert_eq!(ctrl.direction(), ClipboardDirection::TwoWay);
        assert!(gate.is_continuous_enabled());

        let out = ctrl
            .on_local_clipboard_change("live-host-copy".into())
            .expect("opt-in two-way should emit ClientMessage::Clipboard");
        assert!(gate.allow_outbound_message(&out));

        // Turning it back off immediately closes both controller and wire gate.
        assert!(!ctrl.set_local_to_remote(false, &gate).unwrap());
        assert_eq!(ctrl.direction(), ClipboardDirection::RemoteToLocalOnly);
        assert!(ctrl.on_local_clipboard_change("secret-after-off".into()).is_none());
        assert!(!gate.allow_outbound_message(&out));
    }

    #[test]
    fn read_only_and_disabled_sessions_refuse_local_to_remote_opt_in() {
        let gate = ClipboardSendGate::new();
        let mut ro = ClipboardController::new(true, false);
        assert!(ro.set_local_to_remote(true, &gate).is_err());
        assert!(!ro.is_local_to_remote_enabled());
        assert!(!gate.is_continuous_enabled());
        assert_eq!(
            ro.prepare_one_shot_send(Some("hello".into()), &gate)
                .unwrap_err(),
            OneShotError::ReadOnly
        );
        // Remote -> Local still works in read-only mode.
        assert_eq!(
            ro.on_remote_clipboard(ClipboardText::new("from-guest".into()).unwrap()),
            Some("from-guest".into())
        );

        let mut disabled = ClipboardController::new(false, true);
        assert_eq!(disabled.direction(), ClipboardDirection::Disabled);
        assert!(disabled.set_local_to_remote(true, &gate).is_err());
        assert_eq!(
            disabled
                .prepare_one_shot_send(Some("hello".into()), &gate)
                .unwrap_err(),
            OneShotError::Disabled
        );
        assert!(
            disabled
                .on_remote_clipboard(ClipboardText::new("from-guest".into()).unwrap())
                .is_none()
        );
    }

    #[test]
    fn size_limits_and_redacted_debug_prevent_oversize_and_secret_logging() {
        let secret = "TOP_SECRET_API_TOKEN_9f8e7d6c";
        let clip = ClipboardText::new(secret.into()).unwrap();
        let dbg = format!("{clip:?}");
        assert!(!dbg.contains(secret), "Debug output must never leak clipboard text: {dbg}");
        assert!(dbg.contains(&format!("{} bytes", secret.len())));

        let msg = ClientMessage::Clipboard { text: clip };
        let msg_dbg = format!("{msg:?}");
        assert!(
            !msg_dbg.contains(secret),
            "ClientMessage Debug must never leak clipboard text: {msg_dbg}"
        );

        let oversized = "x".repeat(MAX_CLIPBOARD_BYTES + 1);
        assert!(ClipboardText::new(oversized.clone()).is_err());
        let gate = ClipboardSendGate::new();
        let mut ctrl = ClipboardController::new(true, true);
        assert_eq!(
            ctrl.prepare_one_shot_send(Some(oversized), &gate)
                .unwrap_err(),
            OneShotError::TooLarge {
                bytes: MAX_CLIPBOARD_BYTES + 1,
                max: MAX_CLIPBOARD_BYTES
            }
        );
        assert!(!gate.consume_send_permission());
    }

    #[test]
    fn mime_selection_picks_utf8_text_and_ignores_images_and_files() {
        assert_eq!(
            select_text_mime(&["image/png".into(), "text/uri-list".into()]),
            None
        );
        assert_eq!(
            select_text_mime(&[
                "text/html".into(),
                "text/plain".into(),
                "text/plain;charset=utf-8".into(),
            ]),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(
            select_text_mime(&["STRING".into(), "UTF8_STRING".into()]),
            Some("UTF8_STRING")
        );
    }

    #[test]
    fn host_filter_suppresses_echo_of_viewer_write() {
        let mut filter = HostClipboardFilter::default();
        let from_viewer = ClipboardText::new("pasted-from-host".into()).unwrap();
        filter.record_remote_write(&from_viewer);
        assert!(filter.accept_local_change("pasted-from-host".into()).is_none());
        let next = filter
            .accept_local_change("fresh-guest-copy".into())
            .expect("new guest copy should be forwarded");
        assert_eq!(next.as_str(), "fresh-guest-copy");
    }

    #[cfg(unix)]
    #[test]
    fn live_xvfb_x11_clipboard_respects_watch_flag_and_syncs_utf8_text() {
        use std::{os::fd::FromRawFd, sync::mpsc};
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return;
        }
        let read_fd = fds[0];
        let write_fd = fds[1];
        let mut cmd = Command::new("Xvfb");
        cmd.args(["-noreset", "-screen", "0", "320x240x24", "-displayfd", &write_fd.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(write_fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn();
        unsafe { libc::close(write_fd) };
        let Ok(mut xvfb) = child else {
            unsafe { libc::close(read_fd) };
            return;
        };
        let mut reader = BufReader::new(unsafe { std::fs::File::from_raw_fd(read_fd) });
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        let disp_num = line.trim().to_owned();
        if disp_num.is_empty() {
            let _ = xvfb.kill();
            let _ = xvfb.wait();
            return;
        }
        struct XvfbCleanup {
            child: std::process::Child,
            disp_num: String,
        }
        impl Drop for XvfbCleanup {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
                let _ = std::fs::remove_file(format!("/tmp/.X{}-lock", self.disp_num));
                let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{}", self.disp_num));
            }
        }
        let _xvfb = XvfbCleanup {
            child: xvfb,
            disp_num: disp_num.clone(),
        };
        let display = format!(":{disp_num}");

        let (watch_tx, watch_rx) = mpsc::channel();
        let watcher =
            ClipboardWorker::spawn_with_x11_display(false, false, Some(display.clone()), move |text| {
                let _ = watch_tx.send(text);
            })
            .expect("spawn watcher clipboard worker");
        let writer = ClipboardWorker::spawn_with_x11_display(false, false, Some(display), |_| {})
            .expect("spawn writer clipboard worker");

        // 1. With watch_local = false (viewer default), external X11 copies MUST NOT be emitted!
        writer.set_text("host-secret-while-watch-off".into());
        // Synchronize on writer's FIFO command queue so X11 selection ownership is active before step 2.
        assert_eq!(
            writer.read_once(Duration::from_secs(2)).unwrap(),
            Some("host-secret-while-watch-off".into())
        );
        assert!(
            watch_rx.recv_timeout(Duration::from_millis(250)).is_err(),
            "clipboard worker must not emit local clipboard events while watch_local=false"
        );

        // 2. Explicit one-shot read_once still reads the current UTF-8 text.
        assert_eq!(
            watcher.read_once(Duration::from_secs(2)).unwrap(),
            Some("host-secret-while-watch-off".into())
        );

        // 3. Enabling watch_local must NOT retroactively emit the pre-existing secret!
        watcher.set_watch_local(true);
        let _ = watcher.read_once(Duration::from_secs(2)).unwrap();
        assert!(
            watch_rx.recv_timeout(Duration::from_millis(250)).is_err(),
            "enabling watch_local must not retroactively emit pre-existing clipboard text"
        );

        // 4. Subsequent UTF-8 copy IS detected and emitted cleanly.
        writer.set_text("hello-utf8-🚀-привет".into());
        let received = watch_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected live X11 clipboard change notification");
        assert_eq!(received, "hello-utf8-🚀-привет");

        // 5. Turning watch_local back off stops notifications again.
        watcher.set_watch_local(false);
        // FIFO barrier on watcher worker ensures SetWatchLocal(false) has executed before writer copies.
        let _ = watcher.read_once(Duration::from_secs(2)).unwrap();
        writer.set_text("secret-after-watch-disabled".into());
        assert!(
            watch_rx.recv_timeout(Duration::from_millis(250)).is_err(),
            "disabling watch_local must immediately stop emitting local clipboard changes"
        );

        drop(writer);
        drop(watcher);

        // 6. Saturating the 32-slot command queue right before Drop must still shut down promptly
        // without hanging on a dropped `WorkerCommand::Shutdown`.
        let burst = ClipboardWorker::spawn_with_x11_display(
            false,
            false,
            Some(format!(":{disp_num}")),
            |_| {},
        )
        .expect("spawn burst worker");
        for i in 0..64 {
            burst.set_text(format!("burst-{i}"));
        }
        let drop_start = Instant::now();
        drop(burst);
        assert!(
            drop_start.elapsed() < Duration::from_secs(2),
            "ClipboardWorker::drop stalled with saturated command queue"
        );
    }
}
