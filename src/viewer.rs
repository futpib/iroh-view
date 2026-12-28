#[cfg(unix)]
use crate::{
    cuda::{self, CudaGlRegistration},
    wayland_viewer::{WaylandWindow, should_use_wayland_viewer},
    x11::GlWindow,
};
#[cfg(windows)]
use crate::win32_viewer::Win32Window;
use crate::{
    audio,
    capture_types::SurfaceFormat,
    clipboard::{
        ClipboardController, ClipboardDirection, ClipboardSendGate, ClipboardWorker, OneShotError,
    },
    codec::{DecodePreference, Decoder, VideoCodec},
    connection::Peer,
    hotkeys::{HotkeyAction, HotkeyConfig, HotkeyState},
    overlay::{Accent, CardAction},
    protocol::*,
    webcam,
    window_event::{MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_SUPER, WindowEvent},
};
use anyhow::{Result, bail, ensure};
use ffmpeg_next::{
    format::Pixel,
    frame,
    software::scaling::{context::Context as Scaler, flag::Flags},
};
use glow::HasContext;
use serde::Serialize;
#[cfg(unix)]
use std::os::fd::RawFd;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

#[cfg(windows)]
fn should_use_wayland_viewer() -> bool {
    false
}

fn env_scale_override() -> Option<f32> {
    std::env::var("IROH_VIEW_SCALE")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v.clamp(0.5, 4.0))
}

const RING_SLOTS: usize = 3;
const POST_CONNECT_CHEATSHEET_DURATION: Duration = Duration::from_millis(1200);
const TOAST_DURATION: Duration = Duration::from_millis(1500);
/// Short debounce before pausing host video capture when all viewer windows become hidden/minimized
/// so brief WM reparenting or Alt+Tab flickers never cause unnecessary pause/resume keyframe bursts.
const VIDEO_PAUSE_DEBOUNCE: Duration = Duration::from_millis(200);
const VIDEO_STALL_THRESHOLD: Duration = Duration::from_secs(2);
const VIDEO_TIMEOUT_THRESHOLD: Duration = Duration::from_secs(30);
/// Startup grace ceiling for `--duration` while waiting for the first decoded frame (e.g. cold
/// GPU/VAAPI/NVENC/CUDA wake, PipeWire portal setup, or heavy parallel CPU load).
const DURATION_STARTUP_GRACE: Duration = Duration::from_secs(15);
const MAX_CHEATSHEET_QUERY_LEN: usize = 48;

/// Pure, monotonic state machine for `--duration <seconds>` measurement windows.
///
/// Measuring from `start` before the host finishes hardware-encoder probing and delivers the first
/// frame causes short `--duration` runs to exit with zero decoded frames whenever cold GPU wake or
/// host load slows startup. Once the first frame arrives (`on_first_frame`), the full `limit` runs
/// from that instant; if video is not expected (explicitly empty sources, paused, or display
/// asleep/unavailable), it falls back to `start + limit`, while an active startup waits up to
/// `start + limit + DURATION_STARTUP_GRACE` so slow initialization completes without ever hanging.
#[derive(Debug, Clone)]
struct SessionDuration {
    start: Instant,
    limit: Option<Duration>,
    startup_grace: Duration,
    first_frame_at: Option<Instant>,
    sources_received: bool,
}

impl SessionDuration {
    fn new(start: Instant, limit: Option<Duration>) -> Self {
        Self {
            start,
            limit,
            startup_grace: DURATION_STARTUP_GRACE,
            first_frame_at: None,
            sources_received: false,
        }
    }

    fn on_sources_received(&mut self) {
        self.sources_received = true;
    }

    fn on_first_frame(&mut self, at: Instant) {
        if self.first_frame_at.is_none() {
            self.first_frame_at = Some(at.max(self.start));
        }
    }

    fn first_frame_at(&self) -> Option<Instant> {
        self.first_frame_at
    }

    fn expecting_video(&self, sources_empty: bool, paused: bool, host_status: &StreamStatus) -> bool {
        if !self.sources_received {
            return true;
        }
        !paused
            && !sources_empty
            && matches!(
                host_status,
                StreamStatus::Active
                    | StreamStatus::ScreenLocked { .. }
                    | StreamStatus::CaptureRetrying { .. }
            )
    }

    fn deadline(
        &self,
        sources_empty: bool,
        paused: bool,
        host_status: &StreamStatus,
    ) -> Option<Instant> {
        let limit = self.limit?;
        if let Some(first) = self.first_frame_at {
            return Some(first + limit);
        }
        if self.expecting_video(sources_empty, paused, host_status) {
            Some(self.start + limit + self.startup_grace)
        } else {
            Some(self.start + limit)
        }
    }

    fn remaining(
        &self,
        sources_empty: bool,
        paused: bool,
        host_status: &StreamStatus,
        now: Instant,
    ) -> Option<Duration> {
        self.deadline(sources_empty, paused, host_status)
            .map(|d| d.saturating_duration_since(now))
    }

    fn is_expired(
        &self,
        sources_empty: bool,
        paused: bool,
        host_status: &StreamStatus,
        now: Instant,
    ) -> bool {
        self.deadline(sources_empty, paused, host_status)
            .is_some_and(|d| now >= d)
    }

    fn elapsed_seconds(&self, now: Instant) -> f64 {
        let origin = self.first_frame_at.unwrap_or(self.start);
        now.saturating_duration_since(origin).as_secs_f64()
    }
}

/// Pure, monotonic state machine coordinating viewer visibility pause/resume, host-status/source
/// inactivity, stall overlay timing, and the 30-second video timeout watchdog.
///
/// Centralizing all timestamp transitions here prevents stale decoder timestamps (such as a
/// pre-pause `DecodeShared::last_frame`) from rolling the watchdog clock backward when resuming
/// after a long hidden, locked, or empty-source interval.
#[derive(Debug, Clone)]
struct VideoStreamGuard {
    last_activity: Instant,
    invisible_since: Option<Instant>,
    paused: bool,
}

impl VideoStreamGuard {
    fn new(now: Instant) -> Self {
        Self {
            last_activity: now,
            invisible_since: None,
            paused: false,
        }
    }

    fn is_paused(&self) -> bool {
        self.paused
    }

    fn touch(&mut self, at: Instant) {
        if at > self.last_activity {
            self.last_activity = at;
        }
    }

    fn update_visibility(&mut self, any_visible: bool, now: Instant) -> Option<bool> {
        if !any_visible {
            let since = *self.invisible_since.get_or_insert(now);
            if !self.paused && now.saturating_duration_since(since) >= VIDEO_PAUSE_DEBOUNCE {
                self.paused = true;
                self.touch(now);
                return Some(true);
            }
            None
        } else {
            self.invisible_since = None;
            if self.paused {
                self.paused = false;
                self.touch(now);
                return Some(false);
            }
            None
        }
    }

    fn on_decoded_frame(&mut self, decoded_at: Instant) {
        self.touch(decoded_at);
    }

    fn is_suppressed(&self, sources_empty: bool, host_status: &StreamStatus) -> bool {
        self.paused || sources_empty || !matches!(host_status, StreamStatus::Active)
    }

    fn refresh_if_suppressed(
        &mut self,
        sources_empty: bool,
        host_status: &StreamStatus,
        now: Instant,
    ) {
        if self.is_suppressed(sources_empty, host_status) {
            self.touch(now);
        }
    }

    fn stalled_secs(
        &self,
        sources_empty: bool,
        host_status: &StreamStatus,
        now: Instant,
    ) -> Option<u64> {
        if self.is_suppressed(sources_empty, host_status) {
            return None;
        }
        let elapsed = now.saturating_duration_since(self.last_activity);
        (elapsed >= VIDEO_STALL_THRESHOLD).then_some(elapsed.as_secs())
    }

    fn check_timeout(
        &self,
        sources_empty: bool,
        host_status: &StreamStatus,
        now: Instant,
    ) -> Result<()> {
        ensure!(
            self.is_suppressed(sources_empty, host_status)
                || now.saturating_duration_since(self.last_activity) < VIDEO_TIMEOUT_THRESHOLD,
            "no video received for 30 seconds"
        );
        Ok(())
    }

    fn next_deadline(
        &self,
        sources_empty: bool,
        host_status: &StreamStatus,
        now: Instant,
    ) -> Option<Duration> {
        let mut best: Option<Duration> = None;
        if !self.paused
            && let Some(since) = self.invisible_since
        {
            let rem = VIDEO_PAUSE_DEBOUNCE.saturating_sub(now.saturating_duration_since(since));
            best = Some(best.map_or(rem, |b| b.min(rem)));
        }
        if !self.is_suppressed(sources_empty, host_status) {
            let since_frame = now.saturating_duration_since(self.last_activity);
            if since_frame < VIDEO_STALL_THRESHOLD {
                let rem = VIDEO_STALL_THRESHOLD - since_frame;
                best = Some(best.map_or(rem, |b| b.min(rem)));
            }
        }
        best
    }
}

pub struct ViewerOptions {
    pub separate: bool,
    pub fullscreen: bool,
    pub grab: bool,
    pub mic: bool,
    pub webcam: bool,
    pub auto_pick_display: bool,
    pub hotkeys: HotkeyConfig,
    pub scale_override: Option<f32>,
    pub duration: Option<u64>,
    pub stats_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModalOverlay {
    None,
    Switcher { selected: usize },
    Cheatsheet { query: String, selected: usize },
    SendKeys { query: String, selected: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OverlaySpec {
    Switcher {
        monitors: Vec<Source>,
        apps: Vec<String>,
        active_selection: Selection,
        selected_idx: usize,
        fullscreen: bool,
        input_grabbed: bool,
        clipboard_direction: ClipboardDirection,
        clipboard_can_send: bool,
        mic_live: bool,
        mic_can_send: bool,
        webcam_live: bool,
        webcam_can_send: bool,
    },
    Cheatsheet {
        config: HotkeyConfig,
        hold_mode: bool,
        query: String,
        selected: usize,
    },
    SendKeys {
        config: HotkeyConfig,
        query: String,
        selected: usize,
    },
    Card {
        card: crate::overlay::StatusCard,
        transparent: bool,
    },
    TopBanner {
        title: String,
        lines: Vec<String>,
        accent: Accent,
    },
    CornerBadge {
        label: String,
        accent: Accent,
        action: CardAction,
    },
}

impl OverlaySpec {
    fn is_opaque_full(&self) -> bool {
        matches!(self, Self::Card { transparent: false, .. })
    }

    fn blocks_remote_input(&self) -> bool {
        matches!(
            self,
            Self::Switcher { .. }
                | Self::Cheatsheet { .. }
                | Self::SendKeys { .. }
                | Self::Card {
                    transparent: false,
                    ..
                }
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_canvas_overlay(
    host_status: &StreamStatus,
    has_any_frame: bool,
    stalled_secs: Option<u64>,
    modal_overlay: Option<OverlaySpec>,
    top_banner: Option<OverlaySpec>,
    first_source_title: Option<&str>,
    hotkeys: &HotkeyConfig,
    input_forwarding: bool,
) -> Option<OverlaySpec> {
    if let Some(modal) = modal_overlay {
        return Some(modal);
    }
    if let StreamStatus::ScreenLocked { locker } = host_status {
        if has_any_frame {
            // Keep the live lock-screen video visible and interactive instead of obscuring it
            // with an opaque card; surface a non-blocking banner unless a toast is active.
            if let Some(banner) = top_banner {
                return Some(banner);
            }
            let who = if locker.is_empty() {
                "Host session is locked".to_owned()
            } else {
                format!("Screen locker active ({locker})")
            };
            let action = if input_forwarding {
                "type or click to unlock"
            } else {
                "input is read-only"
            };
            return Some(OverlaySpec::TopBanner {
                title: "HOST SCREEN LOCKED".into(),
                lines: vec![format!("{who}  |  {action}")],
                accent: Accent::Amber,
            });
        }
        if let Some(card) = crate::overlay::StatusCard::from_status(host_status) {
            return Some(OverlaySpec::Card {
                card,
                transparent: false,
            });
        }
    }
    if let Some(card) = crate::overlay::StatusCard::from_status(host_status) {
        Some(OverlaySpec::Card {
            card,
            transparent: false,
        })
    } else if !has_any_frame {
        let card = if let Some(secs) = stalled_secs {
            crate::overlay::StatusCard::stalled(secs)
        } else {
            crate::overlay::StatusCard::connecting(first_source_title, Some(hotkeys))
        };
        Some(OverlaySpec::Card {
            card,
            transparent: false,
        })
    } else if let Some(secs) = stalled_secs {
        Some(OverlaySpec::Card {
            card: crate::overlay::StatusCard::stalled(secs),
            transparent: true,
        })
    } else {
        top_banner
    }
}

#[derive(Default, Serialize)]
struct Stats {
    viewer_version: String,
    host_version: Option<String>,
    negotiated_capabilities: Vec<String>,
    seconds: f64,
    frames: u64,
    rendered: u64,
    audio_packets: u64,
    mic_packets_sent: u64,
    webcam_frames_sent: u64,
    webcam_packets_sent: u64,
    recovery_requests: u64,
    decode_ms_total: f64,
    sources_seen: Vec<u64>,
    decoded_sizes: HashMap<u64, [u32; 2]>,
    presentation_sizes: HashMap<u64, [u32; 2]>,
    video_bytes: u64,
    active_sources: usize,
    encoders: HashMap<u64, String>,
    capture: String,
    decoder: String,
    renderer: String,
    last_display_pixel: Vec<u8>,
    selected_path: String,
    path_rtt_ms: Option<f64>,
    host_timing: Vec<crate::metrics::HostTiming>,
    decode_timing: crate::metrics::Timing,
    upload_timing: crate::metrics::Timing,
    present_timing: crate::metrics::Timing,
    gpu_frames: u64,
    copied_frames: u64,
    presentation_drops: u64,
    fec_recovered_frames: u64,
    fec_percent: u8,
}

/// Eventfd-based zero-polling wakeup for the viewer UI thread on Unix.
#[cfg(unix)]
struct WakeFd(RawFd);

#[cfg(unix)]
impl WakeFd {
    fn new() -> Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        ensure!(fd >= 0, "eventfd failed: {}", std::io::Error::last_os_error());
        Ok(Self(fd))
    }

    fn signal(&self) {
        let one: u64 = 1;
        unsafe {
            let _ = libc::write(self.0, (&one as *const u64).cast(), 8);
        }
    }

    fn drain(&self) {
        let mut buf: u64 = 0;
        unsafe {
            let _ = libc::read(self.0, (&mut buf as *mut u64).cast(), 8);
        }
    }

    fn raw(&self) -> RawFd {
        self.0
    }
}

#[cfg(unix)]
impl Drop for WakeFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

#[cfg(windows)]
type WakeFd = crate::win32_viewer::WakeHandle;

/// CPU-side NV12 download/conversion scratchpad owned by the UI thread for fallback uploads,
/// avoiding 33 MB CPU RGBA swscale conversions.
struct SwNv12Converter {
    downloaded: Option<frame::Video>,
    scratch: Option<frame::Video>,
    scaler: Option<Scaler>,
    shape: (Pixel, u32, u32),
}

impl Default for SwNv12Converter {
    fn default() -> Self {
        Self {
            downloaded: None,
            scratch: None,
            scaler: None,
            shape: (Pixel::None, 0, 0),
        }
    }
}

impl SwNv12Converter {
    fn prepare<'a>(&'a mut self, input: &'a frame::Video) -> Result<&'a frame::Video> {
        let is_hw = matches!(
            input.format(),
            Pixel::VAAPI | Pixel::CUDA | Pixel::D3D11 | Pixel::DXVA2_VLD
        );
        let sw: &frame::Video = if is_hw {
            let buf = self.downloaded.get_or_insert_with(frame::Video::empty);
            unsafe {
                ffmpeg_next::ffi::av_frame_unref(buf.as_mut_ptr());
                let code = ffmpeg_next::ffi::av_hwframe_transfer_data(
                    buf.as_mut_ptr(),
                    input.as_ptr(),
                    0,
                );
                ensure!(code >= 0, "hwframe transfer: {}", ffmpeg_next::Error::from(code));
            }
            self.downloaded.as_ref().unwrap()
        } else {
            input
        };
        if matches!(sw.format(), Pixel::NV12 | Pixel::P010LE | Pixel::YUV444P) {
            return Ok(sw);
        }
        let shape = (sw.format(), sw.width(), sw.height());
        if self.shape != shape {
            self.scaler = Some(Scaler::get(
                shape.0,
                shape.1,
                shape.2,
                Pixel::NV12,
                shape.1,
                shape.2,
                Flags::BILINEAR,
            )?);
            self.shape = shape;
        }
        let dst = self.scratch.get_or_insert_with(frame::Video::empty);
        self.scaler.as_mut().unwrap().run(sw, dst)?;
        Ok(self.scratch.as_ref().unwrap())
    }
}

fn color_params(frame: &frame::Video) -> ([f32; 9], [f32; 3], bool) {
    unsafe {
        let ptr = frame.as_ptr();
        let full = (*ptr).color_range == ffmpeg_next::ffi::AVColorRange::AVCOL_RANGE_JPEG;
        let spc = (*ptr).colorspace;
        let bt2020 = matches!(
            spc,
            ffmpeg_next::ffi::AVColorSpace::AVCOL_SPC_BT2020_NCL
                | ffmpeg_next::ffi::AVColorSpace::AVCOL_SPC_BT2020_CL
        );
        // Default HD/4K streams with unspecified VUI matrix to BT.709 (Rec.709).
        let bt709 = spc == ffmpeg_next::ffi::AVColorSpace::AVCOL_SPC_BT709
            || (spc == ffmpeg_next::ffi::AVColorSpace::AVCOL_SPC_UNSPECIFIED
                && (*ptr).width >= 1280);
        let is_hdr =
            (*ptr).color_trc == ffmpeg_next::ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084;
        let (y, rv, gu, gv, bu) = if bt2020 {
            if full {
                (1.0, 1.474600, -0.164553, -0.571353, 1.881400)
            } else {
                (1.164383, 1.678674, -0.187326, -0.650424, 2.141772)
            }
        } else {
            match (full, bt709) {
                (false, false) => (1.164383, 1.596027, -0.391762, -0.812968, 2.017232),
                (false, true) => (1.164383, 1.792741, -0.213249, -0.532909, 2.112402),
                (true, false) => (1.0, 1.402, -0.344136, -0.714136, 1.772),
                (true, true) => (1.0, 1.5748, -0.187324, -0.468124, 1.8556),
            }
        };
        (
            [y, y, y, 0.0, gu, bu, rv, gv, 0.0],
            [
                if full { 0.0 } else { 16.0 / 255.0 },
                128.0 / 255.0,
                128.0 / 255.0,
            ],
            is_hdr,
        )
    }
}

struct TextureSlot {
    id: glow::Texture,
    chroma: glow::Texture,
    chroma_v: glow::Texture,
    width: u32,
    height: u32,
    /// 0 = RGBA, 1 = 2-plane NV12/P010, 2 = 3-plane YUV444.
    yuv_mode: i32,
    sw_format: Pixel,
    // Keep the VAAPI/CUDA hardware frame alive until the GL read fence completes.
    hw_hold: Option<frame::Video>,
    #[cfg(unix)]
    cuda_gl: Option<CudaGlRegistration>,
    fence: Option<glow::Fence>,
}

struct Texture {
    slots: [TextureSlot; RING_SLOTS],
    active: usize,
    next: usize,
    has_frame: bool,
    dmabuf_import_failed: bool,
    dmabuf_verified: bool,
    cuda_import_failed: bool,
    matrix: [f32; 9],
    offset: [f32; 3],
    hdr: bool,
}

enum Upload {
    Gpu,
    Copy,
    Busy,
}

struct Uniforms {
    image: Option<glow::UniformLocation>,
    chroma: Option<glow::UniformLocation>,
    chroma_v: Option<glow::UniformLocation>,
    yuv: Option<glow::UniformLocation>,
    hdr: Option<glow::UniformLocation>,
    conversion: Option<glow::UniformLocation>,
    offset: Option<glow::UniformLocation>,
    rect: Option<glow::UniformLocation>,
}

enum ViewerWindow {
    #[cfg(unix)]
    X11(GlWindow),
    #[cfg(unix)]
    Wayland(WaylandWindow),
    #[cfg(windows)]
    Win32(Win32Window),
}

impl ViewerWindow {
    fn new(title: &str, class: &str, width: u32, height: u32, x: i32, y: i32) -> Result<Self> {
        #[cfg(unix)]
        {
            if should_use_wayland_viewer() {
                let forced = std::env::var("IROH_VIEW_VIEWER_BACKEND").as_deref() == Ok("wayland");
                match WaylandWindow::new(title, class, width, height) {
                    Ok(win) => {
                        eprintln!("Using native Wayland EGL viewer window");
                        return Ok(Self::Wayland(win));
                    }
                    Err(e) if forced => return Err(e),
                    Err(e) => {
                        eprintln!(
                            "Native Wayland viewer unavailable ({e:#}); falling back to X11"
                        );
                    }
                }
            }
            Ok(Self::X11(GlWindow::new(title, class, width, height, x, y)?))
        }
        #[cfg(windows)]
        {
            eprintln!("Using native Win32 WGL viewer window");
            Ok(Self::Win32(Win32Window::new(
                title, class, width, height, x, y,
            )?))
        }
    }

    fn gl(&self) -> &glow::Context {
        match self {
            #[cfg(unix)]
            Self::X11(w) => &w.gl,
            #[cfg(unix)]
            Self::Wayland(w) => &w.gl,
            #[cfg(windows)]
            Self::Win32(w) => &w.gl,
        }
    }

    #[cfg(unix)]
    fn egl(&self) -> Option<&crate::graphics::Egl> {
        match self {
            Self::X11(w) => w.egl.as_ref(),
            Self::Wayland(w) => w.egl.as_ref(),
        }
    }

    fn width(&self) -> u32 {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.width,
            #[cfg(unix)]
            Self::Wayland(w) => w.width,
            #[cfg(windows)]
            Self::Win32(w) => w.width(),
        }
    }

    fn height(&self) -> u32 {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.height,
            #[cfg(unix)]
            Self::Wayland(w) => w.height,
            #[cfg(windows)]
            Self::Win32(w) => w.height(),
        }
    }

    fn dpi_scale(&self) -> f32 {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.dpi_scale(),
            #[cfg(unix)]
            Self::Wayland(w) => w.dpi_scale(),
            #[cfg(windows)]
            Self::Win32(w) => w.dpi_scale(),
        }
    }

    fn is_wayland(&self) -> bool {
        #[cfg(unix)]
        {
            matches!(self, Self::Wayland(_))
        }
        #[cfg(windows)]
        {
            false
        }
    }

    fn make_current(&self) {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.make_current(),
            #[cfg(unix)]
            Self::Wayland(w) => w.make_current(),
            #[cfg(windows)]
            Self::Win32(w) => w.make_current(),
        }
    }

    fn swap(&self) {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.swap(),
            #[cfg(unix)]
            Self::Wayland(w) => w.swap(),
            #[cfg(windows)]
            Self::Win32(w) => w.swap(),
        }
    }

    fn set_pointer_hand(&mut self, hand: bool) {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.set_pointer_hand(hand),
            #[cfg(unix)]
            Self::Wayland(w) => w.set_pointer_hand(hand),
            #[cfg(windows)]
            Self::Win32(w) => w.set_pointer_hand(hand),
        }
    }

    fn set_overlay_cursor_override(&mut self, active: bool) {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.set_overlay_cursor_override(active),
            #[cfg(unix)]
            Self::Wayland(w) => w.set_overlay_cursor_override(active),
            #[cfg(windows)]
            Self::Win32(w) => w.set_overlay_cursor_override(active),
        }
    }

    fn set_remote_cursor_enabled(&mut self, enabled: bool) {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.set_remote_cursor_enabled(enabled),
            #[cfg(unix)]
            Self::Wayland(w) => w.set_remote_cursor_enabled(enabled),
            #[cfg(windows)]
            Self::Win32(w) => w.set_remote_cursor_enabled(enabled),
        }
    }

    fn set_remote_cursor_rgba(
        &mut self,
        width: u16,
        height: u16,
        xhot: u16,
        yhot: u16,
        rgba: &[u8],
    ) -> bool {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.set_remote_cursor_rgba(width, height, xhot, yhot, rgba),
            #[cfg(unix)]
            Self::Wayland(w) => w.set_remote_cursor_rgba(width, height, xhot, yhot, rgba),
            #[cfg(windows)]
            Self::Win32(w) => w.set_remote_cursor_rgba(width, height, xhot, yhot, rgba),
        }
    }

    fn has_native_remote_cursor(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.has_native_remote_cursor(),
            #[cfg(unix)]
            Self::Wayland(w) => w.has_native_remote_cursor(),
            #[cfg(windows)]
            Self::Win32(w) => w.has_native_remote_cursor(),
        }
    }

    fn is_grabbed(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.is_grabbed(),
            #[cfg(unix)]
            Self::Wayland(w) => w.is_grabbed(),
            #[cfg(windows)]
            Self::Win32(w) => w.is_grabbed(),
        }
    }

    fn set_fullscreen(&mut self, fullscreen: bool) {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.set_fullscreen(fullscreen),
            #[cfg(unix)]
            Self::Wayland(w) => w.set_fullscreen(fullscreen),
            #[cfg(windows)]
            Self::Win32(w) => w.set_fullscreen(fullscreen),
        }
    }

    fn set_title(&self, title: &str) {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.set_title(title),
            #[cfg(unix)]
            Self::Wayland(w) => w.set_title(title),
            #[cfg(windows)]
            Self::Win32(w) => w.set_title(title),
        }
    }

    fn grab_input(&mut self) -> Result<()> {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.grab_input(),
            #[cfg(unix)]
            Self::Wayland(w) => w.grab_input(),
            #[cfg(windows)]
            Self::Win32(w) => w.grab_input(),
        }
    }

    fn ungrab_input(&mut self) {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.ungrab_input(),
            #[cfg(unix)]
            Self::Wayland(w) => w.ungrab_input(),
            #[cfg(windows)]
            Self::Win32(w) => w.ungrab_input(),
        }
    }

    #[cfg(unix)]
    fn connection_fd(&self) -> i32 {
        match self {
            Self::X11(w) => w.connection_fd(),
            Self::Wayland(w) => w.connection_fd(),
        }
    }

    fn has_pending_events(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.has_pending_events(),
            #[cfg(unix)]
            Self::Wayland(_) => false,
            #[cfg(windows)]
            Self::Win32(_) => false,
        }
    }

    fn spans_multiple_monitors(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::X11(w) => {
                let win_rect = w
                    .display
                    .geometry(w.window)
                    .unwrap_or((0, 0, w.width, w.height));
                let local_monitors = w.display.monitors().unwrap_or_default();
                window_spans_multiple_monitors(win_rect, &local_monitors)
            }
            #[cfg(unix)]
            Self::Wayland(_) => false,
            #[cfg(windows)]
            Self::Win32(_) => false,
        }
    }

    fn events(&mut self) -> Vec<WindowEvent> {
        match self {
            #[cfg(unix)]
            Self::X11(w) => w.window_events(),
            #[cfg(unix)]
            Self::Wayland(w) => w.events(),
            #[cfg(windows)]
            Self::Win32(w) => w.events(),
        }
    }
}

struct Canvas {
    window: ViewerWindow,
    base_title: String,
    program: glow::Program,
    uniforms: Uniforms,
    vao: glow::VertexArray,
    textures: HashMap<u64, Texture>,
    sources: Vec<Source>,
    cached_bounds: (f32, f32, f32, f32),
    gpu_import_enabled: bool,
    cursor_tex: glow::Texture,
    cursor_shape: Option<(u16, u16, u16, u16)>,
    cursor_pos: Option<(i32, i32)>,
    cursor_visible: bool,
    pointer_inside: bool,
    input_forwarding: bool,
    local_isolated: bool,
    overlay_tex: glow::Texture,
    overlay_cache: Option<(u32, u32, u32, Option<usize>, Option<usize>, OverlaySpec)>,
    overlay_buttons: Vec<crate::overlay::ButtonHit>,
    overlay_hovered: Option<usize>,
    overlay_pressed: Option<usize>,
    overlay_touch_id: Option<i32>,
    overlay_opaque: bool,
    scale_override: Option<f32>,
    dpi_scale: f32,
    visible: bool,
    dirty: bool,
    sw_nv12: SwNv12Converter,
}

impl Canvas {
    fn format_title(
        base_title: &str,
        clipboard_direction: ClipboardDirection,
        mic_live: bool,
        webcam_live: bool,
        grabbed: bool,
    ) -> String {
        let mut title = format!("{base_title} {}", clipboard_direction.title_tag());
        if mic_live {
            title.push_str(" [Mic: LIVE!]");
        }
        if webcam_live {
            title.push_str(" [Cam: LIVE!]");
        }
        if grabbed {
            title.push_str(" [GRABBED]");
        }
        title
    }

    fn new(
        base_title: &str,
        clipboard_direction: ClipboardDirection,
        mic_live: bool,
        webcam_live: bool,
        width: u32,
        height: u32,
        scale_override: Option<f32>,
    ) -> Result<Self> {
        let full_title =
            Self::format_title(base_title, clipboard_direction, mic_live, webcam_live, false);
        let window = ViewerWindow::new(
            &full_title,
            "IrohView",
            width.min(1280),
            height.min(720),
            100,
            460,
        )?;
        unsafe {
            let gl = window.gl();
            let program = gl.create_program().map_err(anyhow::Error::msg)?;
            for (kind, text) in [
                (
                    glow::VERTEX_SHADER,
                    "#version 130\nout vec2 uv; uniform vec4 rect; void main(){ vec2 p[6]=vec2[6](vec2(0,0),vec2(1,0),vec2(0,1),vec2(0,1),vec2(1,0),vec2(1,1)); uv=p[gl_VertexID]; vec2 pos=rect.xy+uv*rect.zw; gl_Position=vec4(pos.x*2-1,1-pos.y*2,0,1); }",
                ),
                (
                    glow::FRAGMENT_SHADER,
                    "#version 130
in vec2 uv;
out vec4 color;
uniform sampler2D image;
uniform sampler2D chroma;
uniform sampler2D chroma_v;
uniform int yuv;
uniform int hdr;
uniform mat3 conversion;
uniform vec3 offset;
vec3 pq_to_linear(vec3 pq) {
    vec3 p = clamp(pq, 0.0, 1.0);
    vec3 pm = pow(p, vec3(1.0 / 78.84375));
    vec3 num = max(pm - 0.8359375, 0.0);
    vec3 den = max(18.8515625 - 18.6875 * pm, 1e-6);
    return pow(num / den, vec3(1.0 / 0.1593017578125)) * 10000.0;
}
void main() {
    if (yuv == 0) {
        color = texture(image, uv);
        return;
    }
    vec3 c;
    if (yuv == 2) {
        c = vec3(texture(image, uv).r, texture(chroma, uv).r, texture(chroma_v, uv).r);
    } else {
        c = vec3(texture(image, uv).r, texture(chroma, uv).rg);
    }
    vec3 rgb = conversion * (c - offset);
    if (hdr == 1) {
        vec3 lin2020 = pq_to_linear(rgb) / 203.0;
        mat3 bt2020_to_709 = mat3(
             1.660491, -0.124550, -0.018151,
            -0.587641,  1.132900, -0.100579,
            -0.072850, -0.008349,  1.118730
        );
        vec3 lin709 = max(bt2020_to_709 * lin2020, 0.0);
        vec3 knee = 0.8 + 0.2 * (1.0 - exp(-max(lin709 - 0.8, 0.0) / 0.2));
        vec3 mapped = mix(lin709, knee, step(vec3(0.8), lin709));
        rgb = mix(mapped * 12.92, 1.055 * pow(max(mapped, 0.0), vec3(1.0 / 2.4)) - 0.055, step(vec3(0.0031308), mapped));
    }
    color = vec4(clamp(rgb, 0.0, 1.0), 1.0);
}",
                ),
            ] {
                let shader = gl.create_shader(kind).map_err(anyhow::Error::msg)?;
                gl.shader_source(shader, text);
                gl.compile_shader(shader);
                ensure!(
                    gl.get_shader_compile_status(shader),
                    "shader: {}",
                    gl.get_shader_info_log(shader)
                );
                gl.attach_shader(program, shader);
                gl.delete_shader(shader);
            }
            gl.link_program(program);
            ensure!(
                gl.get_program_link_status(program),
                "shader link: {}",
                gl.get_program_info_log(program)
            );
            let uniforms = Uniforms {
                image: gl.get_uniform_location(program, "image"),
                chroma: gl.get_uniform_location(program, "chroma"),
                chroma_v: gl.get_uniform_location(program, "chroma_v"),
                yuv: gl.get_uniform_location(program, "yuv"),
                hdr: gl.get_uniform_location(program, "hdr"),
                conversion: gl.get_uniform_location(program, "conversion"),
                offset: gl.get_uniform_location(program, "offset"),
                rect: gl.get_uniform_location(program, "rect"),
            };
            let vao = gl.create_vertex_array().map_err(anyhow::Error::msg)?;
            gl.clear_color(0.08, 0.085, 0.11, 1.0);
            gl.use_program(Some(program));
            gl.bind_vertex_array(Some(vao));
            gl.uniform_1_i32(uniforms.image.as_ref(), 0);
            gl.uniform_1_i32(uniforms.chroma.as_ref(), 1);
            gl.uniform_1_i32(uniforms.chroma_v.as_ref(), 2);
            let cursor_tex = gl.create_texture().map_err(anyhow::Error::msg)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(cursor_tex));
            for param in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::LINEAR as i32);
            }
            for param in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::CLAMP_TO_EDGE as i32);
            }
            let overlay_tex = gl.create_texture().map_err(anyhow::Error::msg)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(overlay_tex));
            for param in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::NEAREST as i32);
            }
            for param in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::CLAMP_TO_EDGE as i32);
            }
            let scale_override = scale_override
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(|v| v.clamp(1.0, 4.0));
            let dpi_scale = env_scale_override()
                .or(scale_override)
                .unwrap_or_else(|| window.dpi_scale());
            let gpu_import_enabled = std::env::var("IROH_VIEW_GPU_IMPORT").as_deref() != Ok("0");
            Ok(Self {
                window,
                base_title: base_title.to_owned(),
                program,
                uniforms,
                vao,
                textures: HashMap::new(),
                sources: Vec::new(),
                cached_bounds: (0.0, 0.0, 1.0, 1.0),
                gpu_import_enabled,
                cursor_tex,
                cursor_shape: None,
                cursor_pos: None,
                cursor_visible: false,
                pointer_inside: false,
                input_forwarding: false,
                local_isolated: false,
                overlay_tex,
                overlay_cache: None,
                overlay_buttons: Vec::new(),
                overlay_hovered: None,
                overlay_pressed: None,
                overlay_touch_id: None,
                overlay_opaque: false,
                scale_override,
                dpi_scale,
                visible: true,
                dirty: true,
                sw_nv12: SwNv12Converter::default(),
            })
        }
    }

    fn set_status_title(&self, direction: ClipboardDirection, mic_live: bool, webcam_live: bool) {
        self.window.set_title(&Self::format_title(
            &self.base_title,
            direction,
            mic_live,
            webcam_live,
            self.window.is_grabbed(),
        ));
    }

    fn refresh_dpi_scale(&mut self) {
        let next = env_scale_override()
            .or(self.scale_override)
            .unwrap_or_else(|| self.window.dpi_scale());
        if (next - self.dpi_scale).abs() >= 0.05 {
            self.dpi_scale = next;
            self.dirty = true;
        }
    }

    fn create_slot(gl: &glow::Context) -> Result<TextureSlot> {
        unsafe {
            let id = gl.create_texture().map_err(anyhow::Error::msg)?;
            let chroma = gl.create_texture().map_err(anyhow::Error::msg)?;
            let chroma_v = gl.create_texture().map_err(anyhow::Error::msg)?;
            for texture in [id, chroma, chroma_v] {
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                for param in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::LINEAR as i32);
                }
                for param in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::CLAMP_TO_EDGE as i32);
                }
            }
            Ok(TextureSlot {
                id,
                chroma,
                chroma_v,
                width: 0,
                height: 0,
                yuv_mode: 1,
                sw_format: Pixel::None,
                hw_hold: None,
                #[cfg(unix)]
                cuda_gl: None,
                fence: None,
            })
        }
    }

    fn upload(
        &mut self,
        source: u64,
        frame: frame::Video,
        pre_exported_dma: Option<frame::Video>,
        export_vaapi_flag: &AtomicBool,
        ensure_current: bool,
    ) -> Result<Upload> {
        if ensure_current {
            self.window.make_current();
        }
        let gl = self.window.gl();
        if let std::collections::hash_map::Entry::Vacant(entry) = self.textures.entry(source) {
            let slots = [
                Self::create_slot(gl)?,
                Self::create_slot(gl)?,
                Self::create_slot(gl)?,
            ];
            entry.insert(Texture {
                slots,
                active: 0,
                next: 0,
                has_frame: false,
                dmabuf_import_failed: false,
                dmabuf_verified: false,
                cuda_import_failed: false,
                matrix: [
                    1.164383, 1.164383, 1.164383, 0.0, -0.391762, 2.017232, 1.596027, -0.812968,
                    0.0,
                ],
                offset: [16.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0],
                hdr: false,
            });
        }
        let texture = self.textures.get_mut(&source).unwrap();

        // Pick the next idle slot in the 3-slot ring; never drop a frame just because
        // the previously drawn slot's GL fence is still in flight on the GPU.
        let mut chosen = None;
        for step in 0..RING_SLOTS {
            let idx = (texture.next + step) % RING_SLOTS;
            let slot = &mut texture.slots[idx];
            if let Some(fence) = slot.fence {
                match unsafe { gl.client_wait_sync(fence, 0, 0) } {
                    glow::ALREADY_SIGNALED | glow::CONDITION_SATISFIED => {
                        unsafe { gl.delete_sync(fence) };
                        slot.fence = None;
                        slot.hw_hold = None;
                        chosen = Some(idx);
                        break;
                    }
                    glow::TIMEOUT_EXPIRED => continue,
                    error => bail!("GPU presentation fence failed: {error:#x}"),
                }
            } else {
                chosen = Some(idx);
                break;
            }
        }
        let Some(slot_idx) = chosen else {
            return Ok(Upload::Busy);
        };

        let gpu_import_enabled = self.gpu_import_enabled;
        let (matrix, offset, is_hdr) = color_params(&frame);
        let w = frame.width();
        let h = frame.height();

        // Path 1: Intel / AMD VAAPI zero-copy EGL DMA-BUF import (NV12 R8+GR88, P010 R16+GR32,
        // or 3-plane YUV444 R8+R8+R8; uses pre-exported DMA-BUF from the decode thread).
        #[cfg(unix)]
        if frame.format() == Pixel::VAAPI
            && !texture.dmabuf_import_failed
            && gpu_import_enabled
            && let Some(egl) = self.window.egl()
        {
            let check_err = !texture.dmabuf_verified;
            let slot = &mut texture.slots[slot_idx];
            let imported = (|| -> Result<(frame::Video, i32)> {
                let dma = match pre_exported_dma {
                    Some(dma) => dma,
                    None => crate::graphics::export_frame(&frame)?,
                };
                let yuv_mode = unsafe {
                    let descriptor =
                        &*(*dma.as_ptr()).data[0].cast::<ffmpeg_next::ffi::AVDRMFrameDescriptor>();
                    let f0 = descriptor.layers[0].format;
                    let f1 = if descriptor.nb_layers > 1 {
                        descriptor.layers[1].format
                    } else {
                        0
                    };
                    let f2 = if descriptor.nb_layers > 2 {
                        descriptor.layers[2].format
                    } else {
                        0
                    };
                    let is_nv12 = descriptor.nb_layers == 2
                        && f0 == u32::from_le_bytes(*b"R8  ")
                        && f1 == u32::from_le_bytes(*b"GR88");
                    let is_p010 = descriptor.nb_layers == 2
                        && f0 == u32::from_le_bytes(*b"R16 ")
                        && f1 == u32::from_le_bytes(*b"GR32");
                    let is_444 = descriptor.nb_layers == 3
                        && f0 == u32::from_le_bytes(*b"R8  ")
                        && f1 == u32::from_le_bytes(*b"R8  ")
                        && f2 == u32::from_le_bytes(*b"R8  ");
                    ensure!(
                        is_nv12 || is_p010 || is_444,
                        "unsupported DMA-BUF plane layout (layers={})",
                        descriptor.nb_layers
                    );
                    if is_444 { 2 } else { 1 }
                };
                egl.import_plane(gl, &dma, 0, w, h, slot.id, check_err)?;
                if yuv_mode == 2 {
                    egl.import_plane(gl, &dma, 1, w, h, slot.chroma, check_err)?;
                    egl.import_plane(gl, &dma, 2, w, h, slot.chroma_v, check_err)?;
                } else {
                    egl.import_plane(
                        gl,
                        &dma,
                        1,
                        w.div_ceil(2),
                        h.div_ceil(2),
                        slot.chroma,
                        check_err,
                    )?;
                }
                Ok((dma, yuv_mode))
            })();
            match imported {
                Ok((dma, yuv_mode)) => {
                    slot.cuda_gl = None;
                    slot.hw_hold = Some(dma);
                    slot.width = w;
                    slot.height = h;
                    slot.yuv_mode = yuv_mode;
                    slot.sw_format = Pixel::None;
                    texture.dmabuf_verified = true;
                    texture.matrix = matrix;
                    texture.offset = offset;
                    texture.hdr = is_hdr;
                    texture.active = slot_idx;
                    texture.next = (slot_idx + 1) % RING_SLOTS;
                    texture.has_frame = true;
                    return Ok(Upload::Gpu);
                }
                Err(e) => {
                    eprintln!("DMA-BUF presentation unavailable ({e:#}); using frame copies");
                    texture.dmabuf_import_failed = true;
                    export_vaapi_flag.store(false, Ordering::Release);
                    slot.width = 0;
                }
            }
        }

        // Path 2: NVIDIA CUDA (NVDEC) zero-copy CUDA-GL interop (NV12, P010, YUV444P).
        #[cfg(unix)]
        if frame.format() == Pixel::CUDA && !texture.cuda_import_failed && gpu_import_enabled {
            let slot = &mut texture.slots[slot_idx];
            let copied = (|| -> Result<i32> {
                let (cuda_ctx, stream, fmt) = unsafe { cuda::frame_cuda_info(&frame)? };
                let needs_reg = !slot
                    .cuda_gl
                    .as_ref()
                    .is_some_and(|reg| reg.matches(cuda_ctx, fmt, w, h));
                if needs_reg {
                    slot.cuda_gl = None;
                    slot.cuda_gl = Some(unsafe {
                        CudaGlRegistration::register(
                            gl,
                            cuda_ctx,
                            [slot.id, slot.chroma, slot.chroma_v],
                            fmt,
                            w,
                            h,
                        )?
                    });
                }
                unsafe {
                    slot.cuda_gl
                        .as_mut()
                        .unwrap()
                        .copy_from_frame(&frame, stream)?;
                }
                Ok(if fmt == SurfaceFormat::Yuv444p { 2 } else { 1 })
            })();
            match copied {
                Ok(yuv_mode) => {
                    slot.hw_hold = Some(frame);
                    slot.width = w;
                    slot.height = h;
                    slot.yuv_mode = yuv_mode;
                    slot.sw_format = Pixel::None;
                    texture.matrix = matrix;
                    texture.offset = offset;
                    texture.hdr = is_hdr;
                    texture.active = slot_idx;
                    texture.next = (slot_idx + 1) % RING_SLOTS;
                    texture.has_frame = true;
                    return Ok(Upload::Gpu);
                }
                Err(e) => {
                    eprintln!("CUDA-GL presentation unavailable ({e:#}); using YUV uploads");
                    texture.cuda_import_failed = true;
                    slot.cuda_gl = None;
                    slot.width = 0;
                }
            }
        }

        // Path 3: Fast planar YUV texture upload fallback (NV12, P010LE, or YUV444P directly
        // to GPU YUV shader; eliminates expensive CPU RGBA swscale + upload).
        #[cfg(windows)]
        let _ = (gpu_import_enabled, pre_exported_dma, export_vaapi_flag, w, h, SurfaceFormat::Nv12);
        let slot = &mut texture.slots[slot_idx];
        #[cfg(unix)]
        {
            slot.cuda_gl = None;
        }
        if slot.hw_hold.take().is_some() {
            slot.width = 0;
        }
        let sw_yuv = self.sw_nv12.prepare(&frame)?;
        let (nw, nh) = (sw_yuv.width(), sw_yuv.height());
        let sw_fmt = sw_yuv.format();
        let yuv_mode = if sw_fmt == Pixel::YUV444P { 2 } else { 1 };
        let realloc = (slot.width, slot.height) != (nw, nh)
            || slot.yuv_mode != yuv_mode
            || slot.sw_format != sw_fmt;
        unsafe {
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            match sw_fmt {
                Pixel::P010LE => {
                    let (cw, ch) = (nw.div_ceil(2), nh.div_ceil(2));
                    gl.bind_texture(glow::TEXTURE_2D, Some(slot.id));
                    gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, (sw_yuv.stride(0) / 2) as i32);
                    if realloc {
                        gl.tex_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            glow::R16 as i32,
                            nw as i32,
                            nh as i32,
                            0,
                            glow::RED,
                            glow::UNSIGNED_SHORT,
                            glow::PixelUnpackData::Slice(Some(sw_yuv.data(0))),
                        );
                    } else {
                        gl.tex_sub_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            0,
                            0,
                            nw as i32,
                            nh as i32,
                            glow::RED,
                            glow::UNSIGNED_SHORT,
                            glow::PixelUnpackData::Slice(Some(sw_yuv.data(0))),
                        );
                    }
                    gl.bind_texture(glow::TEXTURE_2D, Some(slot.chroma));
                    gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, (sw_yuv.stride(1) / 4) as i32);
                    if realloc {
                        gl.tex_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            glow::RG16 as i32,
                            cw as i32,
                            ch as i32,
                            0,
                            glow::RG,
                            glow::UNSIGNED_SHORT,
                            glow::PixelUnpackData::Slice(Some(sw_yuv.data(1))),
                        );
                    } else {
                        gl.tex_sub_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            0,
                            0,
                            cw as i32,
                            ch as i32,
                            glow::RG,
                            glow::UNSIGNED_SHORT,
                            glow::PixelUnpackData::Slice(Some(sw_yuv.data(1))),
                        );
                    }
                }
                Pixel::YUV444P => {
                    for (plane, tex) in [(0, slot.id), (1, slot.chroma), (2, slot.chroma_v)] {
                        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, sw_yuv.stride(plane) as i32);
                        if realloc {
                            gl.tex_image_2d(
                                glow::TEXTURE_2D,
                                0,
                                glow::R8 as i32,
                                nw as i32,
                                nh as i32,
                                0,
                                glow::RED,
                                glow::UNSIGNED_BYTE,
                                glow::PixelUnpackData::Slice(Some(sw_yuv.data(plane))),
                            );
                        } else {
                            gl.tex_sub_image_2d(
                                glow::TEXTURE_2D,
                                0,
                                0,
                                0,
                                nw as i32,
                                nh as i32,
                                glow::RED,
                                glow::UNSIGNED_BYTE,
                                glow::PixelUnpackData::Slice(Some(sw_yuv.data(plane))),
                            );
                        }
                    }
                }
                _ => {
                    let (cw, ch) = (nw.div_ceil(2), nh.div_ceil(2));
                    gl.bind_texture(glow::TEXTURE_2D, Some(slot.id));
                    gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, sw_yuv.stride(0) as i32);
                    if realloc {
                        gl.tex_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            glow::R8 as i32,
                            nw as i32,
                            nh as i32,
                            0,
                            glow::RED,
                            glow::UNSIGNED_BYTE,
                            glow::PixelUnpackData::Slice(Some(sw_yuv.data(0))),
                        );
                    } else {
                        gl.tex_sub_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            0,
                            0,
                            nw as i32,
                            nh as i32,
                            glow::RED,
                            glow::UNSIGNED_BYTE,
                            glow::PixelUnpackData::Slice(Some(sw_yuv.data(0))),
                        );
                    }
                    gl.bind_texture(glow::TEXTURE_2D, Some(slot.chroma));
                    gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, (sw_yuv.stride(1) / 2) as i32);
                    if realloc {
                        gl.tex_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            glow::RG8 as i32,
                            cw as i32,
                            ch as i32,
                            0,
                            glow::RG,
                            glow::UNSIGNED_BYTE,
                            glow::PixelUnpackData::Slice(Some(sw_yuv.data(1))),
                        );
                    } else {
                        gl.tex_sub_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            0,
                            0,
                            cw as i32,
                            ch as i32,
                            glow::RG,
                            glow::UNSIGNED_BYTE,
                            glow::PixelUnpackData::Slice(Some(sw_yuv.data(1))),
                        );
                    }
                }
            }
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
        }
        slot.width = nw;
        slot.height = nh;
        slot.yuv_mode = yuv_mode;
        slot.sw_format = sw_fmt;
        texture.matrix = matrix;
        texture.offset = offset;
        texture.hdr = is_hdr;
        texture.active = slot_idx;
        texture.next = (slot_idx + 1) % RING_SLOTS;
        texture.has_frame = true;
        Ok(Upload::Copy)
    }

    fn bounds(&self) -> (f32, f32, f32, f32) {
        self.cached_bounds
    }

    fn recompute_bounds(&mut self) {
        let x = self.sources.iter().map(|s| s.x).min().unwrap_or(0) as f32;
        let y = self.sources.iter().map(|s| s.y).min().unwrap_or(0) as f32;
        let right = self
            .sources
            .iter()
            .map(|s| i64::from(s.x) + i64::from(s.width))
            .max()
            .unwrap_or(1) as f32;
        let bottom = self
            .sources
            .iter()
            .map(|s| i64::from(s.y) + i64::from(s.height))
            .max()
            .unwrap_or(1) as f32;
        self.cached_bounds = (x, y, (right - x).max(1.0), (bottom - y).max(1.0));
    }

    fn viewport(&self) -> (f32, f32, f32) {
        let (_, _, width, height) = self.bounds();
        let w = self.window.width() as f32;
        let h = self.window.height() as f32;
        let scale = (w / width).min(h / height);
        (
            (w - width * scale) / 2.0,
            (h - height * scale) / 2.0,
            scale,
        )
    }

    fn hit(&self, x: i32, y: i32) -> Option<(u64, i32, i32)> {
        let (left, top, scale) = self.viewport();
        let (bx, by, _, _) = self.bounds();
        let x = (x as f32 - left) / scale + bx;
        let y = (y as f32 - top) / scale + by;
        self.sources
            .iter()
            .rev()
            .find(|s| {
                x >= s.x as f32
                    && y >= s.y as f32
                    && x < s.x as f32 + s.width as f32
                    && y < s.y as f32 + s.height as f32
            })
            .map(|s| (s.id, (x - s.x as f32) as i32, (y - s.y as f32) as i32))
    }

    fn map_to_source(&self, source_id: u64, x: i32, y: i32) -> Option<(i32, i32)> {
        let src = self.sources.iter().find(|s| s.id == source_id)?;
        let (left, top, scale) = self.viewport();
        let (bx, by, _, _) = self.bounds();
        let lx = ((x as f32 - left) / scale + bx - src.x as f32).round() as i32;
        let ly = ((y as f32 - top) / scale + by - src.y as f32).round() as i32;
        Some((
            lx.clamp(0, src.width.saturating_sub(1) as i32),
            ly.clamp(0, src.height.saturating_sub(1) as i32),
        ))
    }

    fn scale_touch_length(&self, len: Option<u32>) -> Option<u32> {
        let v = len?;
        let (_, _, scale) = self.viewport();
        if scale <= 0.0 {
            return Some(v);
        }
        Some(((v as f32) / scale).round().max(0.0) as u32)
    }

    fn draw(
        &mut self,
        host_status: &StreamStatus,
        stalled_secs: Option<u64>,
        modal_overlay: Option<OverlaySpec>,
        top_banner: Option<OverlaySpec>,
        hotkeys: &HotkeyConfig,
        ensure_current: bool,
    ) {
        if ensure_current {
            self.window.make_current();
        }
        let has_any_frame = self
            .sources
            .iter()
            .any(|s| self.textures.get(&s.id).is_some_and(|t| t.has_frame));
        let overlay_spec = resolve_canvas_overlay(
            host_status,
            has_any_frame,
            stalled_secs,
            modal_overlay,
            top_banner,
            self.sources.first().map(|s| s.title.as_str()),
            hotkeys,
            self.input_forwarding,
        );
        let opaque_overlay = overlay_spec
            .as_ref()
            .is_some_and(OverlaySpec::is_opaque_full);
        let (bx, by, _, _) = self.bounds();
        let (left, top, scale) = self.viewport();
        let full_video_cover = !opaque_overlay
            && self.sources.len() == 1
            && has_any_frame
            && left <= 0.5
            && top <= 0.5;
        let mut clear_hand = false;
        unsafe {
            let gl = self.window.gl();
            let win_w = self.window.width();
            let win_h = self.window.height();
            gl.viewport(0, 0, win_w as i32, win_h as i32);
            if !opaque_overlay && !full_video_cover {
                gl.clear(glow::COLOR_BUFFER_BIT);
            }
            if !opaque_overlay {
                for source in &self.sources {
                    if let Some(texture) = self.textures.get_mut(&source.id)
                        && texture.has_frame
                    {
                        let slot = &mut texture.slots[texture.active];
                        gl.active_texture(glow::TEXTURE0);
                        gl.bind_texture(glow::TEXTURE_2D, Some(slot.id));
                        gl.uniform_1_i32(self.uniforms.yuv.as_ref(), slot.yuv_mode);
                        gl.uniform_1_i32(self.uniforms.hdr.as_ref(), i32::from(texture.hdr));
                        if slot.yuv_mode != 0 {
                            gl.active_texture(glow::TEXTURE1);
                            gl.bind_texture(glow::TEXTURE_2D, Some(slot.chroma));
                            if slot.yuv_mode == 2 {
                                gl.active_texture(glow::TEXTURE2);
                                gl.bind_texture(glow::TEXTURE_2D, Some(slot.chroma_v));
                            }
                            gl.uniform_matrix_3_f32_slice(
                                self.uniforms.conversion.as_ref(),
                                false,
                                &texture.matrix,
                            );
                            gl.uniform_3_f32_slice(
                                self.uniforms.offset.as_ref(),
                                &texture.offset,
                            );
                            gl.active_texture(glow::TEXTURE0);
                        }
                        gl.uniform_4_f32(
                            self.uniforms.rect.as_ref(),
                            (left + (source.x as f32 - bx) * scale) / win_w as f32,
                            (top + (source.y as f32 - by) * scale) / win_h as f32,
                            source.width as f32 * scale / win_w as f32,
                            source.height as f32 * scale / win_h as f32,
                        );
                        gl.draw_arrays(glow::TRIANGLES, 0, 6);
                        if slot.hw_hold.is_some() {
                            if let Some(fence) = slot.fence.take() {
                                gl.delete_sync(fence);
                            }
                            slot.fence = Some(
                                gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0)
                                    .expect("GPU completion fence"),
                            );
                        }
                    }
                }
                if self.cursor_visible
                    && !self.suppress_gl_cursor()
                    && let (Some((cw, ch, xhot, yhot)), Some((cx, cy))) =
                        (self.cursor_shape, self.cursor_pos)
                {
                    gl.enable(glow::BLEND);
                    gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                    gl.active_texture(glow::TEXTURE0);
                    gl.bind_texture(glow::TEXTURE_2D, Some(self.cursor_tex));
                    gl.uniform_1_i32(self.uniforms.yuv.as_ref(), 0);
                    gl.uniform_1_i32(self.uniforms.hdr.as_ref(), 0);
                    gl.uniform_4_f32(
                        self.uniforms.rect.as_ref(),
                        (left + ((cx - i32::from(xhot)) as f32 - bx) * scale)
                            / win_w as f32,
                        (top + ((cy - i32::from(yhot)) as f32 - by) * scale)
                            / win_h as f32,
                        f32::from(cw) * scale / win_w as f32,
                        f32::from(ch) * scale / win_h as f32,
                    );
                    gl.draw_arrays(glow::TRIANGLES, 0, 6);
                    gl.disable(glow::BLEND);
                }
            }
            if let Some(spec) = overlay_spec {
                let ow = win_w.max(1);
                let oh = win_h.max(1);
                let dpi_key = (self.dpi_scale * 100.0).round() as u32;
                let transparent = !spec.is_opaque_full();
                let blocks_input = spec.blocks_remote_input();
                let hovered = self.overlay_hovered;
                let pressed = self.overlay_pressed;
                let cache_hit = self.overlay_cache.as_ref().is_some_and(
                    |(w, h, d, hov, prs, prev)| {
                        *w == ow
                            && *h == oh
                            && *d == dpi_key
                            && *hov == hovered
                            && *prs == pressed
                            && *prev == spec
                    },
                );
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.overlay_tex));
                if !cache_hit {
                    let (rgba, buttons) = match &spec {
                        OverlaySpec::Switcher {
                            monitors,
                            apps,
                            active_selection,
                            selected_idx,
                            fullscreen,
                            input_grabbed,
                            clipboard_direction,
                            clipboard_can_send,
                            mic_live,
                            mic_can_send,
                            webcam_live,
                            webcam_can_send,
                        } => crate::overlay::render_switcher_rgba(
                            ow,
                            oh,
                            monitors,
                            apps,
                            active_selection,
                            *selected_idx,
                            *fullscreen,
                            *input_grabbed,
                            *clipboard_direction,
                            *clipboard_can_send,
                            *mic_live,
                            *mic_can_send,
                            *webcam_live,
                            *webcam_can_send,
                            hovered,
                            pressed,
                            self.dpi_scale,
                        ),
                        OverlaySpec::Cheatsheet {
                            config,
                            hold_mode,
                            query,
                            selected,
                        } => crate::overlay::render_cheatsheet_rgba(
                            ow,
                            oh,
                            config,
                            *hold_mode,
                            query,
                            *selected,
                            hovered,
                            pressed,
                            self.dpi_scale,
                        ),
                        OverlaySpec::SendKeys {
                            config,
                            query,
                            selected,
                        } => crate::overlay::render_send_keys_rgba(
                            ow,
                            oh,
                            config,
                            query,
                            *selected,
                            hovered,
                            pressed,
                            self.dpi_scale,
                        ),
                        OverlaySpec::Card { card, transparent } => {
                            crate::overlay::render_card_rgba_interactive(
                                ow,
                                oh,
                                card,
                                *transparent,
                                self.dpi_scale,
                                hovered,
                                pressed,
                            )
                        }
                        OverlaySpec::TopBanner {
                            title,
                            lines,
                            accent,
                        } => (
                            crate::overlay::render_top_banner_rgba(
                                ow,
                                oh,
                                title,
                                lines,
                                *accent,
                                self.dpi_scale,
                            ),
                            Vec::new(),
                        ),
                        OverlaySpec::CornerBadge {
                            label,
                            accent,
                            action,
                        } => crate::overlay::render_corner_badge_rgba(
                            ow,
                            oh,
                            label,
                            *accent,
                            action.clone(),
                            hovered,
                            pressed,
                            self.dpi_scale,
                        ),
                    };
                    gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                    gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::RGBA8 as i32,
                        ow as i32,
                        oh as i32,
                        0,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(&rgba)),
                    );
                    gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                    self.overlay_buttons = buttons;
                    if self.overlay_buttons.is_empty() {
                        self.overlay_hovered = None;
                        self.overlay_pressed = None;
                        clear_hand = true;
                    }
                    self.overlay_cache = Some((ow, oh, dpi_key, hovered, pressed, spec));
                }
                self.overlay_opaque = blocks_input;
                if transparent {
                    gl.enable(glow::BLEND);
                    gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
                }
                gl.uniform_1_i32(self.uniforms.yuv.as_ref(), 0);
                gl.uniform_1_i32(self.uniforms.hdr.as_ref(), 0);
                gl.uniform_4_f32(self.uniforms.rect.as_ref(), 0.0, 0.0, 1.0, 1.0);
                gl.draw_arrays(glow::TRIANGLES, 0, 6);
                if transparent {
                    gl.disable(glow::BLEND);
                }
            } else {
                self.overlay_opaque = false;
                if !self.overlay_buttons.is_empty()
                    || self.overlay_hovered.is_some()
                    || self.overlay_pressed.is_some()
                {
                    self.overlay_buttons.clear();
                    self.overlay_hovered = None;
                    self.overlay_pressed = None;
                    clear_hand = true;
                }
            }
        }
        let overlay_blocks_cursor = self.overlay_opaque;
        self.window
            .set_overlay_cursor_override(overlay_blocks_cursor);
        if clear_hand {
            self.window.set_pointer_hand(false);
        }
        self.window.swap();
        self.dirty = false;
    }

    fn suppress_gl_cursor(&self) -> bool {
        if !self.input_forwarding || !(self.pointer_inside || self.window.is_grabbed()) {
            return false;
        }
        self.local_isolated || self.window.has_native_remote_cursor()
    }

    fn set_cursor_mode(&mut self, input_forwarding: bool, local_isolated: bool) {
        let sync_native = input_forwarding && !local_isolated;
        let prev_suppressed = self.suppress_gl_cursor();
        self.input_forwarding = input_forwarding;
        self.local_isolated = local_isolated;
        self.window.set_remote_cursor_enabled(sync_native);
        if prev_suppressed != self.suppress_gl_cursor() {
            self.dirty = true;
        }
    }

    fn button_at(&self, x: i32, y: i32) -> Option<usize> {
        self.overlay_buttons.iter().position(|b| b.contains(x, y))
    }

    fn handle_overlay_pointer(
        &mut self,
        event: &WindowEvent,
    ) -> (bool, Option<crate::overlay::CardAction>) {
        if self.overlay_buttons.is_empty() && !self.overlay_opaque {
            return (false, None);
        }
        match *event {
            WindowEvent::Motion { x, y } => {
                let hovered = self.button_at(x, y);
                if hovered != self.overlay_hovered {
                    self.overlay_hovered = hovered;
                    self.window.set_pointer_hand(hovered.is_some());
                    self.dirty = true;
                }
                (self.overlay_opaque || hovered.is_some(), None)
            }
            WindowEvent::Leave => {
                if self.overlay_hovered.is_some() || self.overlay_pressed.is_some() {
                    self.overlay_hovered = None;
                    self.overlay_pressed = None;
                    self.window.set_pointer_hand(false);
                    self.dirty = true;
                }
                (self.overlay_opaque, None)
            }
            WindowEvent::Button {
                button: 1,
                down: true,
                x,
                y,
                ..
            } => {
                if let Some(idx) = self.button_at(x, y) {
                    self.overlay_pressed = Some(idx);
                    self.dirty = true;
                    return (true, None);
                }
                (self.overlay_opaque, None)
            }
            WindowEvent::Button {
                button: 1,
                down: false,
                x,
                y,
                ..
            } => {
                let pressed = self.overlay_pressed.take();
                let hit = self.button_at(x, y);
                if pressed.is_some() {
                    self.dirty = true;
                }
                if let Some(idx) = pressed
                    && hit == Some(idx)
                {
                    let action = self.overlay_buttons.get(idx).map(|b| b.action.clone());
                    return (true, action);
                }
                (self.overlay_opaque, None)
            }
            WindowEvent::Touch {
                id,
                phase,
                x,
                y,
                ..
            } => match phase {
                TouchPhase::Down => {
                    if let Some(idx) = self.button_at(x, y) {
                        self.overlay_pressed = Some(idx);
                        self.overlay_touch_id = Some(id);
                        self.dirty = true;
                        return (true, None);
                    }
                    (self.overlay_opaque, None)
                }
                TouchPhase::Motion => {
                    if self.overlay_touch_id == Some(id) {
                        let hit = self.button_at(x, y);
                        if hit != self.overlay_hovered {
                            self.overlay_hovered = hit;
                            self.dirty = true;
                        }
                        return (true, None);
                    }
                    (self.overlay_opaque, None)
                }
                TouchPhase::Up => {
                    if self.overlay_touch_id == Some(id) {
                        self.overlay_touch_id = None;
                        self.overlay_hovered = None;
                        let pressed = self.overlay_pressed.take();
                        let hit = self.button_at(x, y);
                        self.dirty = true;
                        if let Some(idx) = pressed
                            && hit == Some(idx)
                        {
                            let action = self.overlay_buttons.get(idx).map(|b| b.action.clone());
                            return (true, action);
                        }
                        return (true, None);
                    }
                    (self.overlay_opaque, None)
                }
                TouchPhase::Cancel => {
                    if self.overlay_touch_id.take().is_some() {
                        self.overlay_hovered = None;
                        self.overlay_pressed = None;
                        self.dirty = true;
                        return (true, None);
                    }
                    (self.overlay_opaque, None)
                }
                TouchPhase::Frame => (self.overlay_touch_id.is_some() || self.overlay_opaque, None),
            },
            _ => (false, None),
        }
    }

    fn set_cursor_shape(
        &mut self,
        width: u16,
        height: u16,
        xhot: u16,
        yhot: u16,
        rgba: &[u8],
        ensure_current: bool,
    ) {
        if width == 0
            || height == 0
            || rgba.len() != usize::from(width) * usize::from(height) * 4
        {
            return;
        }
        if ensure_current {
            self.window.make_current();
        }
        unsafe {
            let gl = self.window.gl();
            gl.bind_texture(glow::TEXTURE_2D, Some(self.cursor_tex));
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                i32::from(width),
                i32::from(height),
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(rgba)),
            );
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
        }
        self.cursor_shape = Some((width, height, xhot, yhot));
        let prev_suppressed = self.suppress_gl_cursor();
        if !self.local_isolated {
            self.window
                .set_remote_cursor_rgba(width, height, xhot, yhot, rgba);
        }
        if !self.suppress_gl_cursor() || prev_suppressed != self.suppress_gl_cursor() {
            self.dirty = true;
        }
    }

    fn set_cursor_pos(&mut self, x: i32, y: i32, visible: bool) {
        let prev = (self.cursor_pos, self.cursor_visible);
        self.cursor_pos = Some((x, y));
        self.cursor_visible = visible;
        if prev != (self.cursor_pos, self.cursor_visible) && !self.suppress_gl_cursor() {
            self.dirty = true;
        }
    }

    fn sample(&self) -> Vec<u8> {
        self.window.make_current();
        let mut pixel = vec![0; 4];
        let gl = self.window.gl();
        let read_buf = if self.window.is_wayland() {
            glow::BACK
        } else {
            glow::FRONT
        };
        unsafe {
            gl.read_buffer(read_buf);
            gl.read_pixels(
                self.window.width() as i32 / 4,
                self.window.height() as i32 * 3 / 4,
                1,
                1,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut pixel)),
            );
            gl.read_buffer(glow::BACK);
        }
        pixel
    }

    fn set_sources(&mut self, sources: Vec<Source>) {
        self.window.make_current();
        let gl = self.window.gl();
        if self
            .textures
            .keys()
            .any(|id| !sources.iter().any(|s| s.id == *id))
        {
            unsafe {
                gl.finish();
            }
        }
        self.textures.retain(|id, texture| {
            let keep = sources.iter().any(|s| s.id == *id);
            if !keep {
                unsafe {
                    for slot in &mut texture.slots {
                        #[cfg(unix)]
                        {
                            slot.cuda_gl = None;
                        }
                        slot.hw_hold = None;
                        gl.delete_texture(slot.id);
                        gl.delete_texture(slot.chroma);
                        gl.delete_texture(slot.chroma_v);
                        if let Some(fence) = slot.fence.take() {
                            gl.delete_sync(fence);
                        }
                    }
                }
            }
            keep
        });
        self.sources = sources;
        self.recompute_bounds();
        self.dirty = true;
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        self.window.make_current();
        let gl = self.window.gl();
        unsafe {
            gl.finish();
            for t in self.textures.values_mut() {
                for slot in &mut t.slots {
                    #[cfg(unix)]
                    {
                        slot.cuda_gl = None;
                    }
                    slot.hw_hold = None;
                    gl.delete_texture(slot.id);
                    gl.delete_texture(slot.chroma);
                    gl.delete_texture(slot.chroma_v);
                    if let Some(fence) = slot.fence.take() {
                        gl.delete_sync(fence);
                    }
                }
            }
            gl.delete_texture(self.cursor_tex);
            gl.delete_texture(self.overlay_tex);
            gl.delete_program(self.program);
            gl.delete_vertex_array(self.vao);
        }
    }
}

enum DecodeEvent {
    Frame {
        source: u64,
        sequence: u64,
        key: bool,
        data: Vec<u8>,
    },
    Loss(u64),
    Sources(Vec<u64>),
    Codec(u64, VideoCodec),
}

struct DecodedEntry {
    frame: frame::Video,
    dma: Option<frame::Video>,
    decoder_name: &'static str,
    width: u32,
    height: u32,
}

#[derive(Default)]
struct DecodeShared {
    latest: HashMap<u64, DecodedEntry>,
    video_bytes: u64,
    decoded_frames: u64,
    recovery_requests: u64,
    decode_ms_total: f64,
    decode_samples: crate::metrics::Samples,
    decoder_name: &'static str,
    decoded_sizes: HashMap<u64, [u32; 2]>,
    last_frame: Option<Instant>,
    error: Option<String>,
}

struct DecodeTrack {
    decoder: Decoder,
    codec: VideoCodec,
    sequence: u64,
    waiting: bool,
    last_request: Instant,
    consecutive_idr_requests: u32,
}

/// Congestion-safe IDR request backoff: fast initial recovery (100 ms), backing off up to 500 ms
/// if repeated requests haven't produced a clean decoded frame so IDR bursts cannot collapse a
/// congested link.
fn idr_cooldown(consecutive: u32) -> Duration {
    let ms = match consecutive {
        0 => 100,
        1 => 200,
        2 => 350,
        _ => 500,
    };
    Duration::from_millis(ms)
}

fn encode_pref(pref: DecodePreference) -> u8 {
    match pref {
        DecodePreference::Auto => 0,
        DecodePreference::Vaapi => 1,
        DecodePreference::Cuda => 2,
        DecodePreference::Software => 3,
        DecodePreference::D3d11va => 4,
    }
}

fn decode_pref(raw: u8) -> DecodePreference {
    match raw {
        1 => DecodePreference::Vaapi,
        2 => DecodePreference::Cuda,
        3 => DecodePreference::Software,
        4 => DecodePreference::D3d11va,
        _ => DecodePreference::Auto,
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_worker(
    rx: std::sync::mpsc::Receiver<DecodeEvent>,
    recycle_tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    shared: Arc<Mutex<DecodeShared>>,
    pref_atomic: Arc<AtomicU8>,
    export_vaapi_flag: Arc<AtomicBool>,
    commands: mpsc::Sender<ClientMessage>,
    wake: Arc<WakeFd>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    let mut tracks: HashMap<u64, DecodeTrack> = HashMap::new();
    let mut active_sources: Vec<u64> = Vec::new();
    let mut source_codecs: HashMap<u64, VideoCodec> = HashMap::new();

    while !stop.load(Ordering::Relaxed) {
        let Ok(event) = rx.recv() else {
            break;
        };
        match event {
            DecodeEvent::Sources(ids) => {
                tracks.retain(|id, _| ids.contains(id));
                source_codecs.retain(|id, _| ids.contains(id));
                active_sources = ids;
            }
            DecodeEvent::Codec(source, codec) => {
                source_codecs.insert(source, codec);
                if tracks.get(&source).is_some_and(|t| t.codec != codec) {
                    tracks.remove(&source);
                    if !paused.load(Ordering::Acquire) {
                        let _ = commands.try_send(ClientMessage::Keyframe(source));
                    }
                }
            }
            DecodeEvent::Loss(source) => {
                if paused.load(Ordering::Acquire) {
                    if let Some(track) = tracks.get_mut(&source) {
                        track.waiting = true;
                    }
                    continue;
                }
                if let Some(track) = tracks.get_mut(&source) {
                    track.waiting = true;
                    if track.last_request.elapsed() >= idr_cooldown(track.consecutive_idr_requests)
                    {
                        let _ = commands.try_send(ClientMessage::Keyframe(source));
                        track.last_request = Instant::now();
                        track.consecutive_idr_requests =
                            track.consecutive_idr_requests.saturating_add(1);
                        let mut s = shared.lock().unwrap();
                        s.recovery_requests += 1;
                    }
                }
            }
            DecodeEvent::Frame {
                source,
                sequence,
                key,
                data,
            } => {
                if paused.load(Ordering::Acquire) {
                    if let Some(track) = tracks.get_mut(&source) {
                        track.waiting = true;
                        track.sequence = sequence;
                    }
                    let _ = recycle_tx.try_send(data);
                    continue;
                }
                if !active_sources.contains(&source) {
                    let _ = recycle_tx.try_send(data);
                    continue;
                }
                let wanted_codec = source_codecs
                    .get(&source)
                    .copied()
                    .unwrap_or(VideoCodec::H264);
                let pref = decode_pref(pref_atomic.load(Ordering::Acquire));
                let track = match tracks.entry(source) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => {
                        let decoder = match Decoder::new_with(wanted_codec, pref) {
                            Ok(d) => d,
                            Err(err) => {
                                let mut s = shared.lock().unwrap();
                                s.error = Some(format!("decoder init: {err:#}"));
                                wake.signal();
                                return;
                            }
                        };
                        e.insert(DecodeTrack {
                            decoder,
                            codec: wanted_codec,
                            sequence: 0,
                            waiting: true,
                            last_request: Instant::now() - Duration::from_secs(1),
                            consecutive_idr_requests: 0,
                        })
                    }
                };
                if sequence != track.sequence + 1 {
                    track.waiting = true;
                }
                track.sequence = sequence;
                if key {
                    track.waiting = false;
                }
                if track.waiting {
                    if track.last_request.elapsed() >= idr_cooldown(track.consecutive_idr_requests)
                    {
                        let _ = commands.try_send(ClientMessage::Keyframe(source));
                        track.last_request = Instant::now();
                        track.consecutive_idr_requests =
                            track.consecutive_idr_requests.saturating_add(1);
                        let mut s = shared.lock().unwrap();
                        s.recovery_requests += 1;
                    }
                    let _ = recycle_tx.try_send(data);
                    continue;
                }
                let decode_start = Instant::now();
                let payload_len = data.len() as u64;
                let decode_res = track.decoder.decode(&data);
                let _ = recycle_tx.try_send(data);
                let decoded = match decode_res {
                    Ok(f) => f,
                    Err(_) => {
                        track.waiting = true;
                        continue;
                    }
                };
                // Export VAAPI DMA-BUF (which invokes vaSyncSurface) on the decode thread so the
                // UI/input thread never stalls waiting for hardware decode completion.
                let (decoded, dma) = if let Some(decoded) = decoded {
                    #[cfg(unix)]
                    let dma = if decoded.format() == Pixel::VAAPI
                        && export_vaapi_flag.load(Ordering::Acquire)
                    {
                        match crate::graphics::export_frame(&decoded) {
                            Ok(dma) => Some(dma),
                            Err(_) => {
                                export_vaapi_flag.store(false, Ordering::Release);
                                None
                            }
                        }
                    } else {
                        None
                    };
                    #[cfg(windows)]
                    let dma: Option<frame::Video> = {
                        let _ = &export_vaapi_flag;
                        None
                    };
                    (Some(decoded), dma)
                } else {
                    (None, None)
                };
                let elapsed = decode_start.elapsed();
                let mut s = shared.lock().unwrap();
                s.video_bytes += payload_len;
                s.decode_ms_total += elapsed.as_secs_f64() * 1000.0;
                s.decode_samples.record(elapsed);
                s.decoder_name = track.decoder.name;
                if let Some(decoded) = decoded {
                    track.consecutive_idr_requests = 0;
                    let (w, h) = (decoded.width(), decoded.height());
                    s.decoded_frames += 1;
                    s.decoded_sizes.insert(source, [w, h]);
                    s.last_frame = Some(Instant::now());
                    // Overwrite any unpresented older decoded frame for this source so
                    // presentation never lags behind live frames.
                    s.latest.insert(
                        source,
                        DecodedEntry {
                            frame: decoded,
                            dma,
                            decoder_name: track.decoder.name,
                            width: w,
                            height: h,
                        },
                    );
                    drop(s);
                    wake.signal();
                }
            }
        }
    }
}

pub async fn run(
    mut peer: Peer,
    mut request: StreamRequest,
    options: ViewerOptions,
) -> Result<()> {
    let ViewerOptions {
        separate,
        fullscreen,
        grab,
        mic: initial_mic,
        webcam: initial_webcam,
        auto_pick_display,
        hotkeys,
        scale_override,
        duration,
        stats_path,
    } = options;
    for warning in peer.capabilities.clamp_request(&mut request) {
        eprintln!("WARNING: {warning}");
    }
    let host_version = peer.host_version.clone();
    let negotiated_capabilities = peer.capabilities.list();
    let touch_supported = peer.capabilities.has(cap::TOUCH);
    let clipboard_supported = peer.capabilities.has(cap::CLIPBOARD);
    let mic_supported = peer.capabilities.has(cap::MIC);
    let webcam_supported = peer.capabilities.has(cap::WEBCAM);
    let pause_video_supported = peer.capabilities.has(cap::PAUSE_VIDEO);
    let gamepad_supported = peer.capabilities.has(cap::GAMEPAD);
    let clipboard_gate = Arc::new(ClipboardSendGate::new());
    let mic_gate = Arc::new(audio::MicSendGate::new());
    let webcam_gate = Arc::new(webcam::WebcamSendGate::new());
    let decode_paused = Arc::new(AtomicBool::new(false));
    write_message(&mut peer.send, &ClientMessage::Subscribe(request.clone())).await?;
    let wake = Arc::new(WakeFd::new()?);
    let stop = Arc::new(AtomicBool::new(false));
    let (control_tx, control_rx) = std::sync::mpsc::sync_channel(32);
    let (decode_tx, decode_rx) = std::sync::mpsc::sync_channel::<DecodeEvent>(32);
    let (audio_tx, audio_rx) = std::sync::mpsc::sync_channel::<MediaFrame>(8);
    let (mic_tx, mut mic_rx) = mpsc::channel::<MediaFrame>(8);
    let (webcam_tx, mut webcam_rx) = mpsc::channel::<MediaFrame>(4);
    let (recycle_tx, recycle_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
    let (command_tx, command_rx) = mpsc::channel(256);
    let (source_tx, mut source_rx) =
        tokio::sync::watch::channel(Vec::<std::num::NonZeroU64>::new());
    let conn = peer.conn.clone();
    let mic_conn = peer.conn.clone();
    let webcam_conn = peer.conn.clone();
    let recovered = Arc::new(AtomicU64::new(0));
    let audio_packets = Arc::new(AtomicU64::new(0));
    let mic_packets_sent = Arc::new(AtomicU64::new(0));
    let webcam_frames_sent = Arc::new(AtomicU64::new(0));
    let webcam_packets_sent = Arc::new(AtomicU64::new(0));
    let network_recovered = recovered.clone();
    let network_audio_packets = audio_packets.clone();
    let mic_packets_tx = mic_packets_sent.clone();
    let mic_gate_tx = mic_gate.clone();
    let webcam_frames_tx = webcam_frames_sent.clone();
    let webcam_packets_tx = webcam_packets_sent.clone();
    let webcam_gate_tx = webcam_gate.clone();

    let decode_shared = Arc::new(Mutex::new(DecodeShared::default()));
    let decode_pref_atomic = Arc::new(AtomicU8::new(0));
    let export_vaapi_flag = Arc::new(AtomicBool::new(false));
    let decode_thread = {
        let shared = decode_shared.clone();
        let pref = decode_pref_atomic.clone();
        let export_flag = export_vaapi_flag.clone();
        let commands = command_tx.clone();
        let wake = wake.clone();
        let paused = decode_paused.clone();
        let stop = stop.clone();
        let recycle = recycle_tx.clone();
        std::thread::Builder::new()
            .name("video-decode".into())
            .spawn(move || {
                decode_worker(
                    decode_rx,
                    recycle,
                    shared,
                    pref,
                    export_flag,
                    commands,
                    wake,
                    paused,
                    stop,
                )
            })?
    };

    let audio_thread = if request.audio {
        let audio_recycle = recycle_tx.clone();
        Some(
            std::thread::Builder::new()
                .name("audio-playback".into())
                .spawn(move || -> Result<()> {
                    let mut playback: Option<audio::Playback> = None;
                    let mut active = false;
                    loop {
                        let frame = if active {
                            match audio_rx.recv_timeout(audio::PLAYBACK_IDLE_TIMEOUT) {
                                Ok(frame) => frame,
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                    if let Some(p) = playback.as_mut() {
                                        p.on_idle();
                                    }
                                    active = false;
                                    continue;
                                }
                                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        } else {
                            match audio_rx.recv() {
                                Ok(frame) => frame,
                                Err(_) => break,
                            }
                        };
                        if playback.is_none() {
                            match audio::Playback::new() {
                                Ok(p) => playback = Some(p),
                                Err(e) => {
                                    let _ = audio_recycle.try_send(frame.data);
                                    eprintln!(
                                        "Audio playback unavailable ({e:#}); continuing with video only"
                                    );
                                    break;
                                }
                            }
                        }
                        let res = playback.as_mut().unwrap().play(&frame);
                        let _ = audio_recycle.try_send(frame.data);
                        if let Err(e) = res {
                            eprintln!("Audio playback stopped ({e:#}); continuing with video only");
                            break;
                        }
                        active = true;
                    }
                    Ok(())
                })?,
        )
    } else {
        drop(audio_rx);
        None
    };
    drop(recycle_tx);

    let control_decode_tx = decode_tx.clone();
    let control_wake = wake.clone();
    // Each reliable stream has one persistent reader: cancellation mid-message loses framing.
    let control = tokio::spawn(async move {
        loop {
            let message = match read_message_best_effort::<_, ServerMessage>(&mut peer.recv).await {
                Ok(Some(m)) => m,
                Ok(None) => continue,
                Err(e) => {
                    let _ =
                        control_tx.try_send(ServerMessage::Error(format!("connection ended: {e}")));
                    control_wake.signal();
                    break;
                }
            };
            match &message {
                ServerMessage::Sources(sources) => {
                    let video_ids: Vec<std::num::NonZeroU64> = sources
                        .iter()
                        .filter_map(|s| std::num::NonZeroU64::new(s.id))
                        .collect();
                    let _ = control_decode_tx.try_send(DecodeEvent::Sources(
                        video_ids.iter().map(|id| id.get()).collect(),
                    ));
                    let _ = source_tx.send(video_ids);
                }
                ServerMessage::Encoder { source, name, .. } => {
                    let _ = control_decode_tx.try_send(DecodeEvent::Codec(
                        *source,
                        VideoCodec::from_encoder_name(name),
                    ));
                }
                _ => (),
            }
            if control_tx.try_send(message).is_err() {
                break;
            }
            control_wake.signal();
        }
    });

    let audio_enabled = request.audio;
    let trace_enabled = std::env::var_os("IROH_VIEW_TRACE").is_some();
    let network = tokio::spawn(async move {
        let mut reassembler = Reassembler::default();
        let mut video_ids: Vec<std::num::NonZeroU64> = Vec::new();
        loop {
            tokio::select! {
                changed = source_rx.changed() => {
                    if changed.is_err() { break; }
                    video_ids = source_rx.borrow_and_update().clone();
                    reassembler.retain_video_sources(&video_ids);
                }
                packet = conn.read_datagram() => {
                    let Ok(packet) = packet else { break };
                    while let Ok(buf) = recycle_rx.try_recv() {
                        reassembler.recycle_buffer(buf);
                    }
                    if packet.len() < HEADER { continue; }
                    let channel = crate::protocol::MediaChannel::from_wire(
                        u64::from_be_bytes(packet[4..12].try_into().unwrap()),
                    );
                    if let crate::protocol::MediaChannel::Video(vid) = channel
                        && !video_ids.contains(&vid)
                    {
                        continue;
                    }
                    match reassembler.push(&packet) {
                        Ok(Some(frame)) => {
                            network_recovered.store(reassembler.recovered_frames, Ordering::Relaxed);
                            match frame.channel {
                                crate::protocol::MediaChannel::Audio => {
                                    network_audio_packets.fetch_add(1, Ordering::Relaxed);
                                    if audio_enabled {
                                        if let Err(
                                            std::sync::mpsc::TrySendError::Full(dropped)
                                            | std::sync::mpsc::TrySendError::Disconnected(dropped),
                                        ) = audio_tx.try_send(frame)
                                        {
                                            reassembler.recycle_buffer(dropped.data);
                                        }
                                    } else {
                                        reassembler.recycle_buffer(frame.data);
                                    }
                                }
                                crate::protocol::MediaChannel::Video(vid) => {
                                    if let Err(
                                        std::sync::mpsc::TrySendError::Full(DecodeEvent::Frame {
                                            data,
                                            ..
                                        })
                                        | std::sync::mpsc::TrySendError::Disconnected(
                                            DecodeEvent::Frame { data, .. },
                                        ),
                                    ) = decode_tx.try_send(DecodeEvent::Frame {
                                        source: vid.get(),
                                        sequence: frame.sequence,
                                        key: frame.key,
                                        data: frame.data,
                                    }) {
                                        reassembler.recycle_buffer(data);
                                    }
                                }
                            }
                        }
                        Err(e) if trace_enabled => {
                            eprintln!("reassembly: {e:#}");
                        }
                        _ => (),
                    }
                    if let Some(lost_source) = reassembler.take_loss_signal() {
                        let _ = decode_tx.try_send(DecodeEvent::Loss(lost_source.get()));
                    }
                }
            }
        }
    });

    let writer_clipboard_gate = clipboard_gate.clone();
    let writer_mic_gate = mic_gate.clone();
    let writer_webcam_gate = webcam_gate.clone();
    let writer = tokio::spawn(run_outbound_writer(
        peer.send,
        command_rx,
        writer_clipboard_gate,
        writer_mic_gate,
        writer_webcam_gate,
    ));

    let mic_sender = tokio::spawn(async move {
        while let Some(frame) = mic_rx.recv().await {
            // Hard wire-level enforcement: drop any viewer mic datagram unless opt-in is active.
            if !mic_gate_tx.is_enabled() {
                continue;
            }
            let Some(mtu) = mic_conn.max_datagram_size() else {
                continue;
            };
            if let Ok(packets) = fragments(&frame, mtu) {
                for packet in packets {
                    if !mic_gate_tx.is_enabled() {
                        break;
                    }
                    if mic_conn.send_datagram(packet).is_ok() {
                        mic_packets_tx.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    });

    let webcam_sender = tokio::spawn(async move {
        while let Some(frame) = webcam_rx.recv().await {
            // Hard wire-level enforcement: drop any viewer webcam datagram unless opt-in is active.
            if !webcam_gate_tx.is_enabled() {
                continue;
            }
            let Some(mtu) = webcam_conn.max_datagram_size() else {
                continue;
            };
            if let Ok(packets) = fragments(&frame, mtu) {
                let mut sent_all = true;
                for packet in packets {
                    if !webcam_gate_tx.is_enabled() {
                        sent_all = false;
                        break;
                    }
                    if webcam_conn.send_datagram(packet).is_ok() {
                        webcam_packets_tx.fetch_add(1, Ordering::Relaxed);
                    } else {
                        sent_all = false;
                        break;
                    }
                }
                if sent_all {
                    webcam_frames_tx.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    });

    let result = tokio::task::block_in_place(|| {
        ui(
            control_rx,
            decode_shared.clone(),
            decode_pref_atomic,
            export_vaapi_flag,
            command_tx,
            clipboard_gate,
            mic_tx,
            mic_gate,
            webcam_tx,
            webcam_gate,
            decode_paused,
            wake,
            &request,
            separate,
            fullscreen,
            grab,
            initial_mic,
            initial_webcam,
            auto_pick_display,
            hotkeys,
            scale_override,
            duration,
            touch_supported,
            clipboard_supported,
            mic_supported,
            webcam_supported,
            pause_video_supported,
            gamepad_supported,
        )
    });

    stop.store(true, Ordering::Relaxed);
    let path = peer.conn.paths().iter().find(|p| p.is_selected()).map(|p| {
        (
            if p.is_ip() {
                "direct"
            } else if p.is_relay() {
                "relay"
            } else {
                "custom"
            }
            .to_owned(),
            p.rtt().as_secs_f64() * 1000.0,
        )
    });
    peer.conn.close(0u32.into(), b"viewer closed");
    peer.endpoint.close().await;
    crate::connection::close_child(&mut peer.child).await;
    control.abort();
    network.abort();
    writer.abort();
    mic_sender.abort();
    webcam_sender.abort();
    let _ = decode_thread.join();
    if let Some(audio) = audio_thread {
        let _ = audio.join();
    }
    let mut stats = result?;
    stats.viewer_version = APP_VERSION.to_owned();
    stats.host_version = host_version;
    stats.negotiated_capabilities = negotiated_capabilities;
    stats.fec_recovered_frames = recovered.load(Ordering::Relaxed);
    stats.audio_packets = audio_packets.load(Ordering::Relaxed);
    stats.mic_packets_sent = mic_packets_sent.load(Ordering::Relaxed);
    stats.webcam_frames_sent = webcam_frames_sent.load(Ordering::Relaxed);
    stats.webcam_packets_sent = webcam_packets_sent.load(Ordering::Relaxed);
    if let Some((kind, rtt)) = path {
        stats.selected_path = kind;
        stats.path_rtt_ms = Some(rtt);
    }
    let json = serde_json::to_string_pretty(&stats)?;
    if let Some(path) = stats_path {
        std::fs::write(path, &json)?;
    }
    eprintln!("{json}");
    Ok(())
}

struct ViewerMicCapture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ViewerMicCapture {
    fn start(mic_tx: mpsc::Sender<MediaFrame>, mic_gate: Arc<audio::MicSendGate>) -> Result<Self> {
        let mut capture = audio::MicCapture::new()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_w = stop.clone();
        let thread = std::thread::Builder::new()
            .name("mic-capture".into())
            .spawn(move || {
                while !stop_w.load(Ordering::Acquire) {
                    match capture.frame() {
                        Ok(Some(frame)) => {
                            if mic_gate.is_enabled() {
                                let _ = mic_tx.try_send(frame);
                            }
                        }
                        Ok(None) => (),
                        Err(e) => {
                            eprintln!("Microphone capture stopped ({e:#})");
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for ViewerMicCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

struct ViewerWebcamCapture {
    stop: Arc<AtomicBool>,
    keyframe_requested: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    width: u32,
    height: u32,
    fps: u32,
    description: String,
}

impl ViewerWebcamCapture {
    fn start(
        webcam_tx: mpsc::Sender<MediaFrame>,
        webcam_gate: Arc<webcam::WebcamSendGate>,
    ) -> Result<Self> {
        let mut capture = webcam::WebcamCapture::new()?;
        let width = capture.width();
        let height = capture.height();
        let fps = capture.fps();
        let description = capture.description().to_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let keyframe_requested = Arc::new(AtomicBool::new(true));
        let stop_w = stop.clone();
        let kf_w = keyframe_requested.clone();
        let thread = std::thread::Builder::new()
            .name("webcam-capture".into())
            .spawn(move || {
                while !stop_w.load(Ordering::Acquire) {
                    let force_kf = kf_w.swap(false, Ordering::AcqRel);
                    match capture.next_encoded(force_kf) {
                        Ok(Some(frame)) => {
                            if webcam_gate.is_enabled() {
                                let _ = webcam_tx.try_send(frame);
                            }
                        }
                        Ok(None) => {
                            if force_kf {
                                kf_w.store(true, Ordering::Release);
                            }
                        }
                        Err(e) => {
                            eprintln!("Webcam capture stopped ({e:#})");
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            stop,
            keyframe_requested,
            thread: Some(thread),
            width,
            height,
            fps,
            description,
        })
    }

    fn request_keyframe(&self) {
        self.keyframe_requested.store(true, Ordering::Release);
    }
}

impl Drop for ViewerWebcamCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

async fn run_outbound_writer<W: tokio::io::AsyncWrite + Unpin>(
    mut send: W,
    mut command_rx: mpsc::Receiver<ClientMessage>,
    clipboard_gate: Arc<ClipboardSendGate>,
    mic_gate: Arc<audio::MicSendGate>,
    webcam_gate: Arc<webcam::WebcamSendGate>,
) {
    while let Some(message) = command_rx.recv().await {
        // Hard wire-level enforcement: drop outbound local clipboard data unless
        // per-session local->remote sync is enabled or an explicit one-shot permit was granted.
        if !clipboard_gate.allow_outbound_message(&message) {
            continue;
        }
        // Hard wire-level enforcement: never request remote virtual mic activation unless the
        // session's opt-in microphone gate is explicitly enabled.
        if matches!(message, ClientMessage::SetMic { enabled: true }) && !mic_gate.is_enabled() {
            continue;
        }
        // Hard wire-level enforcement: never request remote virtual webcam activation unless the
        // session's opt-in webcam gate is explicitly enabled.
        if matches!(message, ClientMessage::SetWebcam { enabled: true, .. })
            && !webcam_gate.is_enabled()
        {
            continue;
        }
        if write_message(&mut send, &message).await.is_err() {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn ui(
    control: std::sync::mpsc::Receiver<ServerMessage>,
    decode_shared: Arc<Mutex<DecodeShared>>,
    decode_pref_atomic: Arc<AtomicU8>,
    export_vaapi_flag: Arc<AtomicBool>,
    commands: mpsc::Sender<ClientMessage>,
    clipboard_gate: Arc<ClipboardSendGate>,
    mic_tx: mpsc::Sender<MediaFrame>,
    mic_gate: Arc<audio::MicSendGate>,
    webcam_tx: mpsc::Sender<MediaFrame>,
    webcam_gate: Arc<webcam::WebcamSendGate>,
    decode_paused: Arc<AtomicBool>,
    wake: Arc<WakeFd>,
    request: &StreamRequest,
    separate: bool,
    initial_fullscreen: bool,
    initial_grab: bool,
    initial_mic: bool,
    initial_webcam: bool,
    auto_pick_display: bool,
    hotkey_config: HotkeyConfig,
    scale_override: Option<f32>,
    duration: Option<u64>,
    touch_supported: bool,
    clipboard_supported: bool,
    mic_supported: bool,
    webcam_supported: bool,
    pause_video_supported: bool,
    gamepad_supported: bool,
) -> Result<Stats> {
    let mut stats = Stats {
        decoder: "FFmpeg H264 software; NV12 upload".into(),
        fec_percent: request.fec,
        ..Stats::default()
    };
    let mut canvases: HashMap<u64, Canvas> = HashMap::new();
    #[cfg(unix)]
    let mut drm_presenter = if std::env::var("IROH_VIEW_RENDERER").as_deref() == Ok("drm") {
        match crate::drm_kms::DrmPresenter::open() {
            Ok(p) => {
                stats.renderer = if p.supports_async_flip() {
                    "DRM KMS atomic async scanout".into()
                } else {
                    "DRM KMS atomic scanout".into()
                };
                decode_pref_atomic.store(encode_pref(DecodePreference::Vaapi), Ordering::Release);
                export_vaapi_flag.store(true, Ordering::Release);
                Some(p)
            }
            Err(e) => {
                eprintln!("DRM scanout unavailable ({e:#}); falling back to OpenGL window");
                None
            }
        }
    } else {
        None
    };
    #[cfg(windows)]
    let drm_presenter: Option<()> = None;
    let mut last_cursor_shape: Option<(u16, u16, u16, u16, Vec<u8>)> = None;
    let mut last_cursor_pos: Option<(i32, i32, bool)> = None;
    let mut sources: Vec<Source> = Vec::new();
    let mut monitors: Vec<Source> = Vec::new();
    let mut apps: Vec<String> = Vec::new();
    let mut monitors_received = false;
    let mut auto_pick_pending = auto_pick_display;
    let mut window_mapped_at: Option<Instant> = None;
    let mut last_configure_at: Option<Instant> = None;
    let mut active_selection = request.selection.clone();
    let input_allowed = request.input;
    let mut input_active = request.input;
    let mut clipboard = ClipboardController::new(
        request.clipboard && clipboard_supported,
        input_allowed,
    );
    let (local_clip_tx, local_clip_rx) = std::sync::mpsc::sync_channel::<String>(16);
    let clipboard_worker = if request.clipboard && clipboard_supported {
        let clip_wake = wake.clone();
        // `initial_watch_local = false`: under default policy the viewer MUST NOT watch or read
        // local clipboard changes so host secrets can never leak to the remote guest.
        match ClipboardWorker::spawn(should_use_wayland_viewer(), false, move |text| {
            if local_clip_tx.try_send(text).is_ok() {
                clip_wake.signal();
            }
        }) {
            Ok(worker) => {
                eprintln!(
                    "Clipboard sync ready ({}; direction: remote -> local only; local -> remote is opt-in per session)",
                    worker.backend_name()
                );
                Some(worker)
            }
            Err(e) => {
                eprintln!(
                    "Clipboard sync unavailable ({e:#}); continuing without clipboard sync"
                );
                clipboard = ClipboardController::new(false, false);
                None
            }
        }
    } else {
        None
    };
    let mut fullscreen = initial_fullscreen;
    let mut grab_desired = initial_grab && input_allowed && hotkey_config.is_enabled();
    let mut grab_canvas: Option<u64> = None;
    let mic_can_send = mic_supported && input_allowed;
    let mut mic_capture: Option<ViewerMicCapture> = None;
    let mut pending_initial_mic = initial_mic;
    let webcam_can_send = webcam_supported && input_allowed;
    let mut webcam_capture: Option<ViewerWebcamCapture> = None;
    let mut pending_initial_webcam = initial_webcam;
    let mut window_focused = drm_presenter.is_some();
    let gamepad_worker = if request.gamepad && gamepad_supported && input_allowed {
        match crate::gamepad::ViewerGamepadManager::start(commands.clone(), window_focused) {
            Ok(worker) => Some(worker),
            Err(e) => {
                eprintln!("Gamepad hotplug watcher unavailable ({e:#}); continuing without gamepad");
                None
            }
        }
    } else {
        None
    };
    let mut active_canvas_id: Option<u64> = None;
    let mut current_gl_canvas: Option<u64> = None;
    let mut closed_separate_sources: std::collections::HashSet<u64> =
        std::collections::HashSet::new();
    let configure_canvas_renderer = |canvas: &Canvas,
                                     stats_renderer: &mut String,
                                     pref_atomic: &AtomicU8,
                                     export_flag: &AtomicBool| {
        *stats_renderer = unsafe {
            format!(
                "{} ({})",
                canvas.window.gl().get_parameter_string(glow::RENDERER),
                canvas.window.gl().get_parameter_string(glow::VENDOR),
            )
        };
        let pref = DecodePreference::from_renderer(stats_renderer);
        pref_atomic.store(encode_pref(pref), Ordering::Release);
        #[cfg(unix)]
        if canvas.window.egl().is_some() && canvas.gpu_import_enabled {
            export_flag.store(true, Ordering::Release);
        }
        #[cfg(windows)]
        let _ = export_flag;
    };
    let mut hotkey_state = HotkeyState::new(hotkey_config);
    let mut modal = ModalOverlay::None;
    let mut hold_cheatsheet_was_active = false;
    let mut post_connect_banner_was_active = false;
    let mut toast: Option<Toast> = None;
    let mut host_status = StreamStatus::Active;
    let mut last_auto_wake: Option<Instant> = None;
    let mut last_stalled_secs: Option<u64> = None;
    let mut upload_time = crate::metrics::Samples::default();
    let mut present_time = crate::metrics::Samples::default();
    let mut focused = None;
    let mut active_touches: HashMap<i32, (u64, i32, i32)> = HashMap::new();
    let mut touch_frame_dirty = false;
    let mut legacy_touch_id: Option<i32> = None;
    let start = Instant::now();
    let mut session_duration = SessionDuration::new(start, duration.map(Duration::from_secs));
    let mut stream_guard = VideoStreamGuard::new(start);
    #[cfg(unix)]
    let mut pollfds: Vec<libc::pollfd> = Vec::new();

    'ui: loop {
        if session_duration.is_expired(
            sources.is_empty(),
            stream_guard.is_paused(),
            &host_status,
            Instant::now(),
        ) {
            break;
        }
        wake.drain();

        // 1. Control messages (source layout, monitors, status, encoder metadata, host profiling).
        for message in control.try_iter() {
            match message {
                ServerMessage::Performance(timing) => stats.host_timing = timing,
                ServerMessage::Error(e) => bail!(e),
                ServerMessage::Monitors(next_monitors) => {
                    monitors_received = true;
                    if next_monitors.len() <= 1 {
                        auto_pick_pending = false;
                    }
                    if monitors != next_monitors {
                        monitors = next_monitors;
                        if matches!(modal, ModalOverlay::Switcher { .. }) {
                            for canvas in canvases.values_mut() {
                                canvas.dirty = true;
                            }
                        }
                    }
                }
                ServerMessage::Apps(next_apps) => {
                    if apps != next_apps {
                        apps = next_apps;
                        if matches!(modal, ModalOverlay::Switcher { .. }) {
                            for canvas in canvases.values_mut() {
                                canvas.dirty = true;
                            }
                        }
                    }
                }
                ServerMessage::Status(status) => {
                    if host_status != status {
                        eprintln!("Host status: {}", status.log_summary());
                        host_status = status;
                        if !matches!(host_status, StreamStatus::Active) {
                            stream_guard.touch(Instant::now());
                            if drm_presenter.is_none() && canvases.is_empty() {
                                let mut canvas = Canvas::new("IrohView", clipboard.direction(), mic_capture.is_some(), webcam_capture.is_some(), 1280, 720, scale_override)?;
                                canvas.set_cursor_mode(input_active, request.local_isolated_input);
                                if fullscreen {
                                    canvas.window.set_fullscreen(true);
                                }
                                configure_canvas_renderer(
                                    &canvas,
                                    &mut stats.renderer,
                                    &decode_pref_atomic,
                                    &export_vaapi_flag,
                                );
                                current_gl_canvas = Some(0);
                                if window_mapped_at.is_none() {
                                    window_mapped_at = Some(Instant::now());
                                }
                                canvases.insert(0, canvas);
                            }
                        }
                        for canvas in canvases.values_mut() {
                            canvas.dirty = true;
                        }
                    }
                }
                ServerMessage::CursorShape {
                    width,
                    height,
                    xhot,
                    yhot,
                    rgba,
                } => {
                    for (&cid, canvas) in canvases.iter_mut() {
                        let need_current = current_gl_canvas != Some(cid);
                        canvas.set_cursor_shape(width, height, xhot, yhot, &rgba, need_current);
                        current_gl_canvas = Some(cid);
                    }
                    last_cursor_shape = Some((width, height, xhot, yhot, rgba));
                }
                ServerMessage::CursorPos { x, y, visible } => {
                    for canvas in canvases.values_mut() {
                        canvas.set_cursor_pos(x, y, visible);
                    }
                    last_cursor_pos = Some((x, y, visible));
                }
                ServerMessage::Clipboard { text } => {
                    if let Some(to_apply) = clipboard.on_remote_clipboard(text)
                        && let Some(worker) = &clipboard_worker
                    {
                        worker.set_text(to_apply);
                    }
                }
                ServerMessage::MicStatus { active, detail } => {
                    if active {
                        if mic_capture.is_some() {
                            let mute_suffix = hotkey_state
                                .config
                                .mic_shortcut_hint()
                                .map(|h| format!(" ({h} to mute)"))
                                .unwrap_or_default();
                            let sub = if detail.is_empty() {
                                format!("Viewer mic streaming to remote host{mute_suffix}")
                            } else {
                                format!("Remote source: {detail}{mute_suffix}")
                            };
                            show_toast(
                                &mut toast,
                                "MICROPHONE LIVE (LOCAL -> REMOTE)",
                                sub,
                                Accent::Coral,
                            );
                        }
                    } else if mic_capture.is_some() {
                        mic_gate.set_enabled(false);
                        mic_capture = None;
                        let dir = clipboard.direction();
                        for canvas in canvases.values() {
                            canvas.set_status_title(dir, false, webcam_capture.is_some());
                        }
                        show_toast(
                            &mut toast,
                            "MICROPHONE UNAVAILABLE ON HOST",
                            if detail.is_empty() {
                                "Host stopped virtual microphone".into()
                            } else {
                                detail
                            },
                            Accent::Amber,
                        );
                    } else if !detail.is_empty() {
                        eprintln!(
                            "{}",
                            Toast::format_log("MICROPHONE UNAVAILABLE ON HOST", &detail)
                        );
                    }
                }
                ServerMessage::WebcamStatus { active, detail } => {
                    if active {
                        if let Some(cam) = &webcam_capture {
                            cam.request_keyframe();
                            let stop_suffix = hotkey_state
                                .config
                                .webcam_shortcut_hint()
                                .map(|h| format!(" ({h} to stop)"))
                                .unwrap_or_default();
                            let sub = if detail.is_empty() {
                                format!("Viewer webcam streaming to remote host{stop_suffix}")
                            } else {
                                format!("Remote camera: {detail}{stop_suffix}")
                            };
                            show_toast(
                                &mut toast,
                                "WEBCAM LIVE (LOCAL -> REMOTE)",
                                sub,
                                Accent::Coral,
                            );
                        }
                    } else if webcam_capture.is_some() {
                        webcam_gate.set_enabled(false);
                        webcam_capture = None;
                        let dir = clipboard.direction();
                        for canvas in canvases.values() {
                            canvas.set_status_title(dir, mic_capture.is_some(), false);
                        }
                        show_toast(
                            &mut toast,
                            "WEBCAM UNAVAILABLE ON HOST",
                            if detail.is_empty() {
                                "Host stopped virtual webcam".into()
                            } else {
                                detail
                            },
                            Accent::Amber,
                        );
                    } else if !detail.is_empty() {
                        eprintln!(
                            "{}",
                            Toast::format_log("WEBCAM UNAVAILABLE ON HOST", &detail)
                        );
                    }
                }
                ServerMessage::WebcamKeyframe => {
                    if let Some(cam) = &webcam_capture {
                        cam.request_keyframe();
                    }
                }
                ServerMessage::GamepadRumble {
                    slot,
                    strong,
                    weak,
                } => {
                    if let Some(gp) = &gamepad_worker {
                        gp.rumble(slot, strong, weak);
                    }
                }
                ServerMessage::Encoder {
                    source,
                    name,
                    capture,
                    qp,
                    adaptive_bitrate,
                    fec,
                } => {
                    if qp != request.qp {
                        eprintln!(
                            "WARNING: host did not select requested quantizer mode (requested={:?}, active={:?})",
                            request.qp, qp
                        );
                    }
                    if request.adaptive_bitrate && !adaptive_bitrate {
                        eprintln!("WARNING: host did not enable requested adaptive bitrate");
                    }
                    if fec != request.fec && !(request.quality == "auto" && fec >= request.fec) {
                        eprintln!(
                            "WARNING: host selected FEC {fec}% instead of requested {}%",
                            request.fec
                        );
                    }
                    stats.encoders.insert(source, name);
                    stats.capture = capture;
                }
                ServerMessage::Sources(selected) => {
                    session_duration.on_sources_received();
                    ensure!(selected.len() <= MAX_SOURCES, "too many sources");
                    for s in &selected {
                        ensure!(
                            s.width >= 2
                                && s.height >= 2
                                && u64::from(s.width) * u64::from(s.height) <= 33_177_600,
                            "invalid source dimensions"
                        );
                    }
                    if separate {
                        closed_separate_sources.retain(|id| selected.iter().any(|s| s.id == *id));
                        if selected.is_empty() {
                            canvases.retain(|id, _| *id == 0);
                        } else {
                            canvases.retain(|id, _| {
                                selected.iter().any(|s| s.id == *id)
                                    && !closed_separate_sources.contains(id)
                            });
                        }
                        if current_gl_canvas.is_some_and(|id| !canvases.contains_key(&id)) {
                            current_gl_canvas = None;
                        }
                    }
                    if selected.is_empty() {
                        stream_guard.touch(Instant::now());
                        if drm_presenter.is_none()
                            && let std::collections::hash_map::Entry::Vacant(entry) =
                                canvases.entry(0)
                        {
                            let mut canvas = Canvas::new(
                                "IrohView",
                                clipboard.direction(),
                                mic_capture.is_some(),
                                webcam_capture.is_some(),
                                1280,
                                720,
                                scale_override,
                            )?;
                            canvas.set_cursor_mode(input_active, request.local_isolated_input);
                            if fullscreen {
                                canvas.window.set_fullscreen(true);
                            }
                            configure_canvas_renderer(
                                &canvas,
                                &mut stats.renderer,
                                &decode_pref_atomic,
                                &export_vaapi_flag,
                            );
                            current_gl_canvas = Some(0);
                            if window_mapped_at.is_none() {
                                window_mapped_at = Some(Instant::now());
                            }
                            entry.insert(canvas);
                        }
                    }
                    for source in &selected {
                        if !stats.sources_seen.contains(&source.id) {
                            stats.sources_seen.push(source.id);
                        }
                        if separate && closed_separate_sources.contains(&source.id) {
                            continue;
                        }
                        let id = if separate { source.id } else { 0 };
                        if drm_presenter.is_none()
                            && let std::collections::hash_map::Entry::Vacant(entry) =
                                canvases.entry(id)
                        {
                            let mut canvas = Canvas::new(
                                if separate { &source.title } else { "IrohView" },
                                clipboard.direction(),
                                mic_capture.is_some(),
                                webcam_capture.is_some(),
                                if separate { source.width } else { 1280 },
                                if separate { source.height } else { 720 },
                                scale_override,
                            )?;
                            canvas.set_cursor_mode(input_active, request.local_isolated_input);
                            if fullscreen {
                                canvas.window.set_fullscreen(true);
                            }
                            if let Some((cw, ch, xhot, yhot, ref rgba)) = last_cursor_shape {
                                canvas.set_cursor_shape(cw, ch, xhot, yhot, rgba, false);
                            }
                            if let Some((cx, cy, vis)) = last_cursor_pos {
                                canvas.set_cursor_pos(cx, cy, vis);
                            }
                            configure_canvas_renderer(
                                &canvas,
                                &mut stats.renderer,
                                &decode_pref_atomic,
                                &export_vaapi_flag,
                            );
                            current_gl_canvas = Some(id);
                            if window_mapped_at.is_none() {
                                window_mapped_at = Some(Instant::now());
                            }
                            entry.insert(canvas);
                        }
                    }
                    sources = selected;
                    // Only normalize symbolic screen aliases (`--screen primary` / `--screen 1`)
                    // to the concrete monitor name; never overwrite `--app` or `--window` when the
                    // host temporarily substitutes a display source during a lock screen.
                    if !matches!(host_status, StreamStatus::ScreenLocked { .. })
                        && matches!(active_selection, Selection::Screen(_))
                        && let [single] = sources.as_slice()
                        && single.kind == "screen"
                    {
                        active_selection = Selection::Screen(single.title.clone());
                    }
                    for (id, canvas) in &mut canvases {
                        canvas.set_sources(
                            sources
                                .iter()
                                .filter(|s| !separate || s.id == *id)
                                .cloned()
                                .collect(),
                        );
                    }
                }
            }
        }

        // 1b. Outbound local -> remote clipboard changes (only produced when explicitly opted in).
        while let Ok(local_text) = local_clip_rx.try_recv() {
            if let Some(msg) = clipboard.on_local_clipboard_change(local_text) {
                let _ = commands.try_send(msg);
            }
        }

        // 2. Process X11 viewer events, hotkeys, interactive overlays, and remote input forwarding.
        // If a grabbed canvas was removed (e.g. separate-window source closed), clear grab tracking.
        if let Some(gid) = grab_canvas
            && !canvases.contains_key(&gid)
        {
            grab_canvas = None;
        }
        if grab_desired && grab_canvas.is_none() {
            let target_id = active_canvas_id
                .filter(|id| canvases.contains_key(id))
                .or_else(|| canvases.keys().next().copied());
            if let Some(id) = target_id
                && let Some(canvas) = canvases.get_mut(&id)
                && canvas.window.grab_input().is_ok()
            {
                grab_canvas = Some(id);
                canvas.set_status_title(
                    clipboard.direction(),
                    mic_capture.is_some(),
                    webcam_capture.is_some(),
                );
                show_toast(
                    &mut toast,
                    "INPUT GRABBED",
                    format!(
                        "System hotkeys -> remote  |  {} to release",
                        hotkey_state.config.grab_shortcut_hint()
                    ),
                    Accent::Blue,
                );
                canvas.dirty = true;
            }
        }

        let mut pending_actions: std::collections::VecDeque<CardAction> =
            std::collections::VecDeque::new();
        let mut canvases_to_close: Vec<u64> = Vec::new();
        if pending_initial_mic {
            pending_initial_mic = false;
            pending_actions.push_back(CardAction::ToggleMic);
        }
        if pending_initial_webcam {
            pending_initial_webcam = false;
            pending_actions.push_back(CardAction::ToggleWebcam);
        }
        let canvas_count = canvases.len();
        for (&canvas_id, canvas) in canvases.iter_mut() {
            let events = canvas.window.events();
            let mut idx = 0;
            while idx < events.len() {
                let event = events[idx].clone();
                idx += 1;
                if matches!(event, WindowEvent::Close) {
                    if separate && canvas_count > 1 {
                        canvases_to_close.push(canvas_id);
                        break;
                    }
                    break 'ui;
                }
                if matches!(
                    event,
                    WindowEvent::FocusIn
                        | WindowEvent::Key { down: true, .. }
                        | WindowEvent::Button { down: true, .. }
                        | WindowEvent::Motion { .. }
                        | WindowEvent::Touch {
                            phase: TouchPhase::Down,
                            ..
                        }
                ) {
                    active_canvas_id = Some(canvas_id);
                    if !matches!(event, WindowEvent::Motion { .. }) {
                        window_focused = true;
                    }
                }
                if matches!(
                    event,
                    WindowEvent::Enter
                        | WindowEvent::Motion { .. }
                        | WindowEvent::Button { .. }
                ) && !canvas.pointer_inside
                {
                    canvas.pointer_inside = true;
                    canvas.dirty = true;
                } else if matches!(event, WindowEvent::Leave)
                    && canvas.pointer_inside
                    && !canvas.window.is_grabbed()
                {
                    canvas.pointer_inside = false;
                    canvas.dirty = true;
                }
                // Filter X11 auto-repeat KeyRelease+KeyPress pairs on the configured escape key so
                // holding the escape key for the cheatsheet never stutters.
                if let WindowEvent::Key {
                    keysym,
                    keycode,
                    down: false,
                    time,
                    ..
                } = event
                    && let Some(esc) = hotkey_state.config.escape_key
                    && let Some(WindowEvent::Key {
                        keycode: next_kc,
                        down: true,
                        time: next_time,
                        ..
                    }) = events.get(idx)
                    && keycode == *next_kc
                    && time == *next_time
                    && keysym == esc.keysym
                {
                    idx += 1;
                    continue;
                }
                if matches!(event, WindowEvent::Expose | WindowEvent::Configure) {
                    if matches!(event, WindowEvent::Configure) {
                        canvas.refresh_dpi_scale();
                        if auto_pick_pending {
                            last_configure_at = Some(Instant::now());
                        }
                    }
                    canvas.dirty = true;
                }
                if let WindowEvent::Visibility(visible) = event {
                    canvas.visible = visible;
                    if visible {
                        canvas.dirty = true;
                    } else if grab_canvas == Some(canvas_id) {
                        canvas.window.ungrab_input();
                        canvas.set_status_title(
                    clipboard.direction(),
                    mic_capture.is_some(),
                    webcam_capture.is_some(),
                );
                        grab_canvas = None;
                        grab_desired = false;
                        hotkey_state.reset();
                        if input_active {
                            let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));
                        }
                    }
                    continue;
                }
                if matches!(event, WindowEvent::Unmap) && grab_canvas == Some(canvas_id) {
                    canvas.window.ungrab_input();
                    canvas.set_status_title(
                    clipboard.direction(),
                    mic_capture.is_some(),
                    webcam_capture.is_some(),
                );
                    grab_canvas = None;
                    grab_desired = false;
                    hotkey_state.reset();
                    if input_active {
                        let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));
                    }
                }
                let synthetic_grab_focus =
                    matches!(event, WindowEvent::FocusOut { synthetic_grab: true });
                if matches!(event, WindowEvent::FocusOut { synthetic_grab: false } | WindowEvent::Unmap) {
                    window_focused = false;
                    hotkey_state.reset();
                }

                // 2a. Interactive overlay pointer events (status buttons, switcher tiles, cheatsheet, send-keys).
                if let ModalOverlay::SendKeys { query, selected } = &mut modal
                    && let WindowEvent::Button {
                        button: button @ (4 | 5),
                        down: true,
                        ..
                    } = event
                {
                    let len = hotkey_state
                        .config
                        .filtered_reserved_key_bindings(query)
                        .len();
                    if len > 0 {
                        let cur = (*selected).min(len - 1);
                        *selected = if button == 4 {
                            cur.saturating_sub(3)
                        } else {
                            (cur + 3).min(len - 1)
                        };
                        canvas.dirty = true;
                    }
                    continue;
                }
                let (consumed, action) = canvas.handle_overlay_pointer(&event);
                if let Some(action) = action {
                    pending_actions.push_back(action);
                }
                if consumed {
                    continue;
                }

                // 2b. Modal overlay keyboard navigation (cheatsheet/send-keys live filter, switcher arrows, Esc, Enter).
                if !matches!(modal, ModalOverlay::None)
                    && let WindowEvent::Key {
                        keysym,
                        keycode,
                        state,
                        down,
                        ..
                    } = event
                {
                    if let ModalOverlay::SendKeys { query, selected } = &mut modal {
                        let (hk_consumed, hk_action) =
                            hotkey_state.handle_key(keysym, keycode, state, down);
                        if let Some(hk) = hk_action {
                            pending_actions.push_back(CardAction::RunHotkey(hk));
                            continue;
                        }
                        if hk_consumed {
                            continue;
                        }
                        if down {
                            let ctrl = (state & MOD_CTRL) != 0;
                            let alt = (state & MOD_ALT) != 0;
                            let super_key = (state & MOD_SUPER) != 0;
                            let filtered = hotkey_state
                                .config
                                .filtered_reserved_key_bindings(query);
                            match keysym {
                                0xff1b => {
                                    // Esc clears active filter first; second Esc closes submenu.
                                    if !query.is_empty() {
                                        query.clear();
                                        *selected = 0;
                                        canvas.dirty = true;
                                    } else {
                                        hotkey_state.swallow_keycode(keycode);
                                        pending_actions.push_back(CardAction::CloseOverlay);
                                    }
                                }
                                0xff08 => {
                                    if query.pop().is_some() {
                                        *selected = 0;
                                        canvas.dirty = true;
                                    }
                                }
                                0x75 | 0x55 | 0x77 | 0x57 if ctrl && !alt && !super_key => {
                                    if !query.is_empty() {
                                        query.clear();
                                        *selected = 0;
                                        canvas.dirty = true;
                                    }
                                }
                                0xff52 | 0xfe20 => {
                                    if !filtered.is_empty() {
                                        let len = filtered.len();
                                        *selected = (*selected % len + len - 1) % len;
                                        canvas.dirty = true;
                                    }
                                }
                                0xff54 | 0xff09 => {
                                    if !filtered.is_empty() {
                                        let len = filtered.len();
                                        let back =
                                            keysym == 0xff09 && (state & MOD_SHIFT) != 0;
                                        *selected = if back {
                                            (*selected % len + len - 1) % len
                                        } else {
                                            (*selected + 1) % len
                                        };
                                        canvas.dirty = true;
                                    }
                                }
                                0xff55 => {
                                    // PageUp
                                    if !filtered.is_empty() {
                                        let cur = (*selected).min(filtered.len() - 1);
                                        *selected = cur.saturating_sub(8);
                                        canvas.dirty = true;
                                    }
                                }
                                0xff56 => {
                                    // PageDown
                                    if !filtered.is_empty() {
                                        let cur = (*selected).min(filtered.len() - 1);
                                        *selected = (cur + 8).min(filtered.len() - 1);
                                        canvas.dirty = true;
                                    }
                                }
                                0xff50 => {
                                    // Home
                                    if !filtered.is_empty() {
                                        *selected = 0;
                                        canvas.dirty = true;
                                    }
                                }
                                0xff57 => {
                                    // End
                                    if !filtered.is_empty() {
                                        *selected = filtered.len() - 1;
                                        canvas.dirty = true;
                                    }
                                }
                                0xff0d | 0xff8d => {
                                    hotkey_state.swallow_keycode(keycode);
                                    if let Some(entry) = filtered
                                        .get((*selected).min(filtered.len().saturating_sub(1)))
                                    {
                                        pending_actions.push_back(CardAction::SendRemoteKeys {
                                            label: entry.label.clone(),
                                            keysyms: entry.keysyms.clone(),
                                        });
                                    } else {
                                        pending_actions.push_back(CardAction::CloseOverlay);
                                    }
                                }
                                0x20..=0x7e if !ctrl && !alt && !super_key => {
                                    if query.chars().count() < MAX_CHEATSHEET_QUERY_LEN {
                                        let ch = (keysym as u8 as char).to_ascii_lowercase();
                                        query.push(ch);
                                        *selected = 0;
                                        canvas.dirty = true;
                                    }
                                }
                                _ => (),
                            }
                        }
                        continue;
                    }
                    if let ModalOverlay::Cheatsheet { query, selected } = &mut modal {
                        // Allow global chord hotkeys (e.g. Ctrl+Alt+Shift+H or Ctrl+Alt+Shift+/)
                        // to toggle the cheatsheet closed cleanly.
                        let (hk_consumed, hk_action) =
                            hotkey_state.handle_key(keysym, keycode, state, down);
                        if let Some(hk) = hk_action {
                            pending_actions.push_back(CardAction::RunHotkey(hk));
                            continue;
                        }
                        if hk_consumed {
                            continue;
                        }
                        if down {
                            let ctrl = (state & MOD_CTRL) != 0;
                            let alt = (state & MOD_ALT) != 0;
                            let super_key = (state & MOD_SUPER) != 0;
                            let filtered = hotkey_state.config.filtered_cheatsheet_entries(query);
                            match keysym {
                                0xff1b => {
                                    // Esc clears active filter first; second Esc closes cheatsheet.
                                    if !query.is_empty() {
                                        query.clear();
                                        *selected = 0;
                                        canvas.dirty = true;
                                    } else {
                                        hotkey_state.swallow_keycode(keycode);
                                        pending_actions.push_back(CardAction::CloseOverlay);
                                    }
                                }
                                0xff08 => {
                                    // BackSpace
                                    if query.pop().is_some() {
                                        *selected = 0;
                                        canvas.dirty = true;
                                    }
                                }
                                0x75 | 0x55 | 0x77 | 0x57 if ctrl && !alt && !super_key => {
                                    // Ctrl+U / Ctrl+W clears search filter.
                                    if !query.is_empty() {
                                        query.clear();
                                        *selected = 0;
                                        canvas.dirty = true;
                                    }
                                }
                                0xff52 | 0xfe20 => {
                                    // Up / Shift+Tab
                                    if !filtered.is_empty() {
                                        let len = filtered.len();
                                        *selected = (*selected % len + len - 1) % len;
                                        canvas.dirty = true;
                                    }
                                }
                                0xff54 | 0xff09 => {
                                    // Down / Tab (Shift+Tab moves up)
                                    if !filtered.is_empty() {
                                        let len = filtered.len();
                                        let back =
                                            keysym == 0xff09 && (state & MOD_SHIFT) != 0;
                                        *selected = if back {
                                            (*selected % len + len - 1) % len
                                        } else {
                                            (*selected + 1) % len
                                        };
                                        canvas.dirty = true;
                                    }
                                }
                                0xff0d | 0xff8d => {
                                    // Enter runs the highlighted matching shortcut, or closes if none.
                                    hotkey_state.swallow_keycode(keycode);
                                    if let Some(entry) =
                                        filtered.get((*selected).min(filtered.len().saturating_sub(1)))
                                    {
                                        if let Some(hk) = entry.action {
                                            pending_actions.push_back(CardAction::RunHotkey(hk));
                                        } else {
                                            pending_actions.push_back(CardAction::CloseOverlay);
                                        }
                                    }
                                }
                                0x20..=0x7e if !ctrl && !alt && !super_key => {
                                    if query.chars().count() < MAX_CHEATSHEET_QUERY_LEN {
                                        let ch = (keysym as u8 as char).to_ascii_lowercase();
                                        query.push(ch);
                                        *selected = 0;
                                        canvas.dirty = true;
                                    }
                                }
                                _ => (),
                            }
                        }
                        continue;
                    }
                    let (hk_consumed, hk_action) =
                        hotkey_state.handle_key(keysym, keycode, state, down);
                    if let Some(hk) = hk_action {
                        pending_actions.push_back(CardAction::RunHotkey(hk));
                        continue;
                    }
                    if hk_consumed {
                        continue;
                    }
                    if down {
                        let total_slots = monitors.len() + 1 + apps.len();
                        match keysym {
                            0xff1b => {
                                hotkey_state.swallow_keycode(keycode);
                                pending_actions.push_back(CardAction::CloseOverlay);
                            }
                            0xff0d | 0xff8d => {
                                // Return / KP_Enter
                                hotkey_state.swallow_keycode(keycode);
                                if let ModalOverlay::Switcher { selected } = modal {
                                    if let Some(m) = monitors.get(selected) {
                                        pending_actions.push_back(CardAction::SwitchSelection(
                                            Selection::Screen(m.title.clone()),
                                        ));
                                    } else if selected == monitors.len() {
                                        pending_actions
                                            .push_back(CardAction::SwitchSelection(Selection::Layout));
                                    } else if let Some(app) =
                                        apps.get(selected.saturating_sub(monitors.len() + 1))
                                    {
                                        pending_actions.push_back(CardAction::SwitchSelection(
                                            Selection::App(app.clone()),
                                        ));
                                    } else {
                                        pending_actions
                                            .push_back(CardAction::SwitchSelection(Selection::Layout));
                                    }
                                } else {
                                    pending_actions.push_back(CardAction::CloseOverlay);
                                }
                            }
                            0xff51 | 0xff52 | 0xfe20 => {
                                // Left / Up / Shift+Tab
                                if let ModalOverlay::Switcher { selected } = &mut modal
                                    && total_slots > 0
                                {
                                    *selected = (*selected + total_slots - 1) % total_slots;
                                    canvas.dirty = true;
                                }
                            }
                            0xff53 | 0xff54 | 0xff09 => {
                                // Right / Down / Tab
                                if let ModalOverlay::Switcher { selected } = &mut modal
                                    && total_slots > 0
                                {
                                    let back = keysym == 0xff09 && (state & MOD_SHIFT) != 0;
                                    *selected = if back {
                                        (*selected + total_slots - 1) % total_slots
                                    } else {
                                        (*selected + 1) % total_slots
                                    };
                                    canvas.dirty = true;
                                }
                            }
                            _ => {
                                if let Some(hk) = crate::hotkeys::map_action_keysym(
                                    keysym,
                                    (state & MOD_SHIFT) != 0,
                                ) {
                                    hotkey_state.swallow_keycode(keycode);
                                    if let Some(ca) = hotkey_to_card_action(
                                        hk,
                                        &monitors,
                                        &active_selection,
                                        &mut toast,
                                    ) {
                                        pending_actions.push_back(ca);
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }

                // 2c. Global viewer hotkeys (Moonlight Ctrl+Alt+Shift and/or Looking Glass escape key).
                if let WindowEvent::Key {
                    keysym,
                    keycode,
                    state,
                    down,
                    ..
                } = event
                {
                    let (hk_consumed, hk_action) =
                        hotkey_state.handle_key(keysym, keycode, state, down);
                    if let Some(hk) = hk_action {
                        if let Some(ca) =
                            hotkey_to_card_action(hk, &monitors, &active_selection, &mut toast)
                        {
                            pending_actions.push_back(ca);
                        } else {
                            canvas.dirty = true;
                        }
                    }
                    if hk_consumed {
                        continue;
                    }
                }

                // 2d. Chord+Click zoom into a monitor while viewing Full Layout.
                if let WindowEvent::Button {
                    button: 1,
                    down: true,
                    x: bx,
                    y: by,
                    state,
                } = event
                    && hotkey_state.is_chord_click(state)
                    && matches!(active_selection, Selection::Layout)
                    && !monitors.is_empty()
                {
                    if let Some((_, rx, ry)) = canvas.hit(bx, by)
                        && let Some(m) = monitors.iter().find(|m| {
                            rx >= m.x
                                && ry >= m.y
                                && rx < m.x + m.width as i32
                                && ry < m.y + m.height as i32
                        })
                    {
                        pending_actions.push_back(CardAction::SwitchSelection(Selection::Screen(
                            m.title.clone(),
                        )));
                        continue;
                    }
                }

                if !input_active {
                    continue;
                }
                if matches!(
                    event,
                    WindowEvent::Key { down: true, .. }
                        | WindowEvent::Touch {
                            phase: TouchPhase::Down,
                            ..
                        }
                )
                    && matches!(host_status, StreamStatus::DisplayAsleep)
                    && last_auto_wake
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
                {
                    let _ = commands.try_send(ClientMessage::Action(HostAction::WakeDisplay));
                    last_auto_wake = Some(Instant::now());
                }
                let input = match event {
                    WindowEvent::Motion { x, y } => canvas.hit(x, y).map(|(source, x, y)| {
                        focused = Some(source);
                        Input::Motion { source, x, y }
                    }),
                    WindowEvent::Button {
                        button, down, x, y, ..
                    } => canvas.hit(x, y).map(|(source, x, y)| {
                        focused = Some(source);
                        let _ = commands.try_send(ClientMessage::Input(Input::Motion {
                            source,
                            x,
                            y,
                        }));
                        Input::Button {
                            source,
                            button,
                            down,
                        }
                    }),
                    WindowEvent::Key { keysym, down, .. } => focused
                        .filter(|id| canvas.sources.iter().any(|s| s.id == *id))
                        .or_else(|| canvas.sources.first().map(|s| s.id))
                        .map(|source| Input::Key {
                            source,
                            keysym,
                            down,
                        }),
                    WindowEvent::Touch {
                        id,
                        phase,
                        x,
                        y,
                        major,
                        minor,
                        orientation,
                        pressure,
                    } => {
                        if touch_supported {
                            match phase {
                                TouchPhase::Down => canvas.hit(x, y).map(|(source, sx, sy)| {
                                    focused = Some(source);
                                    active_touches.insert(id, (source, sx, sy));
                                    touch_frame_dirty = true;
                                    Input::Touch {
                                        source,
                                        id,
                                        phase: TouchPhase::Down,
                                        x: sx,
                                        y: sy,
                                        major: canvas.scale_touch_length(major),
                                        minor: canvas.scale_touch_length(minor),
                                        orientation,
                                        pressure,
                                    }
                                }),
                                TouchPhase::Motion => {
                                    if let Some(&(source, _, _)) = active_touches.get(&id)
                                        && let Some((sx, sy)) = canvas.map_to_source(source, x, y)
                                    {
                                        active_touches.insert(id, (source, sx, sy));
                                        touch_frame_dirty = true;
                                        Some(Input::Touch {
                                            source,
                                            id,
                                            phase: TouchPhase::Motion,
                                            x: sx,
                                            y: sy,
                                            major: canvas.scale_touch_length(major),
                                            minor: canvas.scale_touch_length(minor),
                                            orientation,
                                            pressure,
                                        })
                                    } else {
                                        None
                                    }
                                }
                                TouchPhase::Up => {
                                    if let Some((source, last_x, last_y)) = active_touches.remove(&id)
                                    {
                                        let (sx, sy) = canvas
                                            .map_to_source(source, x, y)
                                            .unwrap_or((last_x, last_y));
                                        touch_frame_dirty = true;
                                        Some(Input::Touch {
                                            source,
                                            id,
                                            phase: TouchPhase::Up,
                                            x: sx,
                                            y: sy,
                                            major: None,
                                            minor: None,
                                            orientation: None,
                                            pressure: None,
                                        })
                                    } else {
                                        None
                                    }
                                }
                                TouchPhase::Cancel => {
                                    touch_frame_dirty = false;
                                    if let Some((_, (source, _, _))) = active_touches.drain().next() {
                                        Some(Input::Touch {
                                            source,
                                            id: 0,
                                            phase: TouchPhase::Cancel,
                                            x: 0,
                                            y: 0,
                                            major: None,
                                            minor: None,
                                            orientation: None,
                                            pressure: None,
                                        })
                                    } else {
                                        None
                                    }
                                }
                                TouchPhase::Frame => {
                                    if touch_frame_dirty {
                                        touch_frame_dirty = false;
                                        let source = active_touches
                                            .values()
                                            .next()
                                            .map(|(s, _, _)| *s)
                                            .or(focused)
                                            .or_else(|| canvas.sources.first().map(|s| s.id))
                                            .unwrap_or(0);
                                        Some(Input::Touch {
                                            source,
                                            id: 0,
                                            phase: TouchPhase::Frame,
                                            x: 0,
                                            y: 0,
                                            major: None,
                                            minor: None,
                                            orientation: None,
                                            pressure: None,
                                        })
                                    } else {
                                        None
                                    }
                                }
                            }
                        } else {
                            // Best-effort single-finger fallback ONLY when the remote host does
                            // not advertise the `touch` capability.
                            match phase {
                                TouchPhase::Down if legacy_touch_id.is_none() => {
                                    canvas.hit(x, y).map(|(source, sx, sy)| {
                                        focused = Some(source);
                                        legacy_touch_id = Some(id);
                                        active_touches.insert(id, (source, sx, sy));
                                        let _ = commands.try_send(ClientMessage::Input(
                                            Input::Motion {
                                                source,
                                                x: sx,
                                                y: sy,
                                            },
                                        ));
                                        Input::Button {
                                            source,
                                            button: 1,
                                            down: true,
                                        }
                                    })
                                }
                                TouchPhase::Motion if legacy_touch_id == Some(id) => {
                                    if let Some(&(source, _, _)) = active_touches.get(&id)
                                        && let Some((sx, sy)) = canvas.map_to_source(source, x, y)
                                    {
                                        active_touches.insert(id, (source, sx, sy));
                                        Some(Input::Motion {
                                            source,
                                            x: sx,
                                            y: sy,
                                        })
                                    } else {
                                        None
                                    }
                                }
                                TouchPhase::Up | TouchPhase::Cancel
                                    if legacy_touch_id == Some(id)
                                        || (phase == TouchPhase::Cancel
                                            && legacy_touch_id.is_some()) =>
                                {
                                    let tid = legacy_touch_id.take().unwrap_or(id);
                                    active_touches.remove(&tid).map(|(source, _, _)| Input::Button {
                                        source,
                                        button: 1,
                                        down: false,
                                    })
                                }
                                _ => None,
                            }
                        }
                    }
                    WindowEvent::FocusOut { .. } if !synthetic_grab_focus => {
                        active_touches.clear();
                        legacy_touch_id = None;
                        touch_frame_dirty = false;
                        Some(Input::ReleaseAll)
                    }
                    _ => None,
                };
                if let Some(input) = input {
                    match commands.try_send(ClientMessage::Input(input)) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            bail!("input channel unavailable");
                        }
                        Err(mpsc::error::TrySendError::Full(msg)) => {
                            // Drop coalescable pointer motion under transient backpressure;
                            // deliver state-changing keys/buttons/touch reliably so inputs never stick.
                            if !matches!(msg, ClientMessage::Input(Input::Motion { .. })) {
                                commands
                                    .blocking_send(msg)
                                    .map_err(|_| anyhow::anyhow!("input channel unavailable"))?;
                            }
                        }
                    }
                }
            }
        }
        for cid in canvases_to_close {
            if let Some(mut closed) = canvases.remove(&cid) {
                if grab_canvas == Some(cid) {
                    closed.window.ungrab_input();
                    grab_canvas = None;
                    grab_desired = false;
                }
                if current_gl_canvas == Some(cid) {
                    current_gl_canvas = None;
                }
                if active_canvas_id == Some(cid) {
                    active_canvas_id = None;
                }
                closed_separate_sources.insert(cid);
            }
        }
        if separate && canvases.is_empty() && !closed_separate_sources.is_empty() {
            break 'ui;
        }

        // Apply any viewer/hotkey actions triggered in this event batch.
        while let Some(action) = pending_actions.pop_front() {
            match action {
                CardAction::CloseViewer => break 'ui,
                CardAction::CloseOverlay => {
                    modal = ModalOverlay::None;
                }
                CardAction::RunHotkey(hk) => {
                    modal = ModalOverlay::None;
                    if let Some(ca) =
                        hotkey_to_card_action(hk, &monitors, &active_selection, &mut toast)
                    {
                        // Running ToggleCheatsheet from inside the cheatsheet should just close it.
                        if !matches!(ca, CardAction::ToggleCheatsheet) {
                            pending_actions.push_back(ca);
                        }
                    }
                }
                CardAction::Host(host_action) => {
                    let _ = commands.try_send(ClientMessage::Action(host_action));
                    stream_guard.touch(Instant::now());
                }
                CardAction::SwitchSelection(selection) => {
                    if input_active {
                        let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));
                    }
                    let _ = commands.try_send(ClientMessage::SetSelection(selection.clone()));
                    active_selection = selection.clone();
                    auto_pick_pending = false;
                    modal = ModalOverlay::None;
                    stream_guard.touch(Instant::now());
                    show_selection_toast(&mut toast, &selection, &monitors);
                }
                CardAction::ToggleMic => {
                    if mic_capture.is_some() {
                        mic_gate.set_enabled(false);
                        mic_capture = None;
                        let _ = commands.try_send(ClientMessage::SetMic { enabled: false });
                        let dir = clipboard.direction();
                        for canvas in canvases.values() {
                            canvas.set_status_title(dir, false, webcam_capture.is_some());
                        }
                        show_toast(
                            &mut toast,
                            "MICROPHONE MUTED",
                            "Viewer microphone capture closed",
                            Accent::Blue,
                        );
                    } else if !mic_supported {
                        show_toast(
                            &mut toast,
                            "MICROPHONE UNAVAILABLE",
                            "Remote host does not support microphone forwarding",
                            Accent::Amber,
                        );
                    } else if !input_allowed {
                        show_toast(
                            &mut toast,
                            "MICROPHONE BLOCKED",
                            "Read-only session (--no-input) blocks viewer -> remote mic",
                            Accent::Amber,
                        );
                    } else {
                        match ViewerMicCapture::start(mic_tx.clone(), mic_gate.clone()) {
                            Ok(cap_handle) => {
                                mic_gate.set_enabled(true);
                                mic_capture = Some(cap_handle);
                                let _ = commands.try_send(ClientMessage::SetMic { enabled: true });
                                let dir = clipboard.direction();
                                for canvas in canvases.values() {
                                    canvas.set_status_title(dir, true, webcam_capture.is_some());
                                }
                                let mute_suffix = hotkey_state
                                    .config
                                    .mic_shortcut_hint()
                                    .map(|h| format!(" ({h} to mute)"))
                                    .unwrap_or_default();
                                show_toast(
                                    &mut toast,
                                    "MICROPHONE LIVE (LOCAL -> REMOTE)",
                                    format!("Streaming viewer mic to host{mute_suffix}"),
                                    Accent::Coral,
                                );
                            }
                            Err(e) => {
                                mic_gate.set_enabled(false);
                                show_toast(
                                    &mut toast,
                                    "MICROPHONE UNAVAILABLE",
                                    format!("{e:#}"),
                                    Accent::Amber,
                                );
                            }
                        }
                    }
                }
                CardAction::ToggleWebcam => {
                    if webcam_capture.is_some() {
                        webcam_gate.set_enabled(false);
                        webcam_capture = None;
                        let _ = commands.try_send(ClientMessage::SetWebcam {
                            enabled: false,
                            width: 0,
                            height: 0,
                            fps: 0,
                        });
                        let dir = clipboard.direction();
                        for canvas in canvases.values() {
                            canvas.set_status_title(dir, mic_capture.is_some(), false);
                        }
                        show_toast(
                            &mut toast,
                            "WEBCAM STOPPED",
                            "Viewer webcam capture closed",
                            Accent::Blue,
                        );
                    } else if !webcam_supported {
                        show_toast(
                            &mut toast,
                            "WEBCAM UNAVAILABLE",
                            "Remote host does not support webcam forwarding",
                            Accent::Amber,
                        );
                    } else if !input_allowed {
                        show_toast(
                            &mut toast,
                            "WEBCAM BLOCKED",
                            "Read-only session (--no-input) blocks viewer -> remote webcam",
                            Accent::Amber,
                        );
                    } else {
                        match ViewerWebcamCapture::start(webcam_tx.clone(), webcam_gate.clone()) {
                            Ok(cap_handle) => {
                                let w = cap_handle.width;
                                let h = cap_handle.height;
                                let f = cap_handle.fps;
                                let desc = cap_handle.description.clone();
                                webcam_gate.set_enabled(true);
                                webcam_capture = Some(cap_handle);
                                let _ = commands.try_send(ClientMessage::SetWebcam {
                                    enabled: true,
                                    width: w,
                                    height: h,
                                    fps: f,
                                });
                                let dir = clipboard.direction();
                                for canvas in canvases.values() {
                                    canvas.set_status_title(dir, mic_capture.is_some(), true);
                                }
                                let stop_suffix = hotkey_state
                                    .config
                                    .webcam_shortcut_hint()
                                    .map(|h| format!(" ({h} to stop)"))
                                    .unwrap_or_default();
                                show_toast(
                                    &mut toast,
                                    "WEBCAM LIVE (LOCAL -> REMOTE)",
                                    format!(
                                        "Streaming {desc} ({w}x{h}@{f}fps) to host{stop_suffix}"
                                    ),
                                    Accent::Coral,
                                );
                            }
                            Err(e) => {
                                webcam_gate.set_enabled(false);
                                show_toast(
                                    &mut toast,
                                    "WEBCAM UNAVAILABLE",
                                    format!("{e:#}"),
                                    Accent::Amber,
                                );
                            }
                        }
                    }
                }
                CardAction::ToggleSwitcher => {
                    if matches!(modal, ModalOverlay::Switcher { .. }) {
                        modal = ModalOverlay::None;
                    } else {
                        if input_active {
                            let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));
                        }
                        let initial = match &active_selection {
                            Selection::Screen(name) => monitors
                                .iter()
                                .position(|m| m.title == *name)
                                .unwrap_or(0),
                            Selection::Layout => monitors.len(),
                            Selection::App(app) => apps
                                .iter()
                                .position(|a| a.eq_ignore_ascii_case(app))
                                .map(|i| monitors.len() + 1 + i)
                                .unwrap_or_else(|| {
                                    if !apps.is_empty() {
                                        monitors.len() + 1
                                    } else {
                                        0
                                    }
                                }),
                            _ => 0,
                        };
                        modal = ModalOverlay::Switcher { selected: initial };
                    }
                }
                CardAction::ToggleCheatsheet => {
                    if matches!(modal, ModalOverlay::Cheatsheet { .. }) {
                        modal = ModalOverlay::None;
                    } else {
                        if input_active {
                            let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));
                        }
                        modal = ModalOverlay::Cheatsheet {
                            query: String::new(),
                            selected: 0,
                        };
                    }
                }
                CardAction::ToggleSendKeys => {
                    if matches!(modal, ModalOverlay::SendKeys { .. }) {
                        modal = ModalOverlay::None;
                    } else {
                        if input_active {
                            let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));
                        }
                        modal = ModalOverlay::SendKeys {
                            query: String::new(),
                            selected: 0,
                        };
                    }
                }
                CardAction::SendRemoteKeys { label, keysyms } => {
                    modal = ModalOverlay::None;
                    if !input_allowed {
                        show_toast(
                            &mut toast,
                            "INPUT DISABLED",
                            "Read-only session (--no-input) blocks sending keys",
                            Accent::Amber,
                        );
                    } else if !input_active {
                        show_toast(
                            &mut toast,
                            "INPUT PAUSED",
                            "Resume input forwarding before sending keys to remote",
                            Accent::Amber,
                        );
                    } else if let Some(target_source) = focused
                        .filter(|id| sources.iter().any(|s| s.id == *id))
                        .or_else(|| sources.first().map(|s| s.id))
                    {
                        for input_ev in
                            crate::hotkeys::synthetic_key_sequence(target_source, &keysyms)
                        {
                            let _ = commands.try_send(ClientMessage::Input(input_ev));
                        }
                        show_toast(&mut toast, "SENT TO REMOTE", label, Accent::Blue);
                    } else {
                        show_toast(
                            &mut toast,
                            "NO REMOTE SOURCE",
                            "Wait for remote video before sending keys",
                            Accent::Amber,
                        );
                    }
                }
                CardAction::ToggleFullscreen => {
                    if input_active {
                        let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));
                    }
                    fullscreen = !fullscreen;
                    for canvas in canvases.values_mut() {
                        canvas.window.set_fullscreen(fullscreen);
                    }
                    show_toast(
                        &mut toast,
                        if fullscreen {
                            "FULLSCREEN: ON"
                        } else {
                            "FULLSCREEN: OFF"
                        },
                        "",
                        Accent::Blue,
                    );
                }
                CardAction::ToggleGrab => {
                    if !input_allowed {
                        show_toast(
                            &mut toast,
                            "INPUT READ-ONLY",
                            "Started with --no-input (or local screen without --input)",
                            Accent::Amber,
                        );
                    } else if !hotkey_state.config.is_enabled() {
                        show_toast(
                            &mut toast,
                            "CANNOT GRAB INPUT",
                            "Hotkeys are disabled; enable hotkeys so you can ungrab",
                            Accent::Amber,
                        );
                    } else if grab_canvas.is_some() || grab_desired {
                        grab_desired = false;
                        if let Some(gid) = grab_canvas.take()
                            && let Some(canvas) = canvases.get_mut(&gid)
                        {
                            canvas.window.ungrab_input();
                            canvas.set_status_title(
                    clipboard.direction(),
                    mic_capture.is_some(),
                    webcam_capture.is_some(),
                );
                        }
                        if input_active {
                            let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));
                        }
                        show_toast(
                            &mut toast,
                            "INPUT RELEASED",
                            format!(
                                "Local system hotkeys restored  |  {} to grab",
                                hotkey_state.config.grab_shortcut_hint()
                            ),
                            Accent::Amber,
                        );
                    } else {
                        input_active = true;
                        let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));
                        let target_id = active_canvas_id
                            .filter(|id| canvases.contains_key(id))
                            .or_else(|| canvases.keys().next().copied());
                        if let Some(id) = target_id
                            && let Some(canvas) = canvases.get_mut(&id)
                        {
                            match canvas.window.grab_input() {
                                Ok(()) => {
                                    grab_desired = true;
                                    grab_canvas = Some(id);
                                    canvas.set_status_title(
                                        clipboard.direction(),
                                        mic_capture.is_some(),
                                        webcam_capture.is_some(),
                                    );
                                    show_toast(
                                        &mut toast,
                                        "INPUT GRABBED",
                                        format!(
                                            "System hotkeys -> remote  |  {} to release",
                                            hotkey_state.config.grab_shortcut_hint()
                                        ),
                                        Accent::Blue,
                                    );
                                }
                                Err(e) => {
                                    grab_desired = false;
                                    show_toast(
                                        &mut toast,
                                        "INPUT GRAB FAILED",
                                        format!("{e:#}"),
                                        Accent::Amber,
                                    );
                                }
                            }
                        }
                    }
                }
                CardAction::ToggleInput => {
                    if !input_allowed {
                        show_toast(
                            &mut toast,
                            "INPUT READ-ONLY",
                            "Started with --no-input (or local screen without --input)",
                            Accent::Amber,
                        );
                    } else {
                        input_active = !input_active;
                        if !input_active {
                            grab_desired = false;
                            if let Some(gid) = grab_canvas.take()
                                && let Some(canvas) = canvases.get_mut(&gid)
                            {
                                canvas.window.ungrab_input();
                                canvas.set_status_title(
                                    clipboard.direction(),
                                    mic_capture.is_some(),
                                    webcam_capture.is_some(),
                                );
                            }
                            let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));
                        }
                        show_toast(
                            &mut toast,
                            if input_active {
                                "INPUT FORWARDING: ON"
                            } else {
                                "INPUT FORWARDING: PAUSED"
                            },
                            "",
                            if input_active {
                                Accent::Blue
                            } else {
                                Accent::Amber
                            },
                        );
                    }
                }
                CardAction::ToggleClipboardSend => {
                    let next = !clipboard.is_local_to_remote_enabled();
                    match clipboard.set_local_to_remote(next, &clipboard_gate) {
                        Ok(enabled) => {
                            if let Some(worker) = &clipboard_worker {
                                worker.set_watch_local(enabled);
                            }
                            let dir = clipboard.direction();
                            for canvas in canvases.values() {
                                canvas.set_status_title(
                                    dir,
                                    mic_capture.is_some(),
                                    webcam_capture.is_some(),
                                );
                            }
                            if enabled {
                                let stop_suffix = hotkey_state
                                    .config
                                    .clipboard_toggle_shortcut_hint()
                                    .map(|h| format!(" ({h} to stop)"))
                                    .unwrap_or_default();
                                show_toast(
                                    &mut toast,
                                    "CLIPBOARD: TWO-WAY (LOCAL <-> REMOTE)",
                                    format!("Local clipboard syncs to remote this session only{stop_suffix}"),
                                    Accent::Amber,
                                );
                            } else {
                                show_toast(
                                    &mut toast,
                                    "CLIPBOARD: REMOTE -> LOCAL ONLY",
                                    "Safe default restored; local clipboard will not be sent to remote",
                                    Accent::Blue,
                                );
                            }
                        }
                        Err(reason) => {
                            show_toast(
                                &mut toast,
                                "CLIPBOARD SEND UNAVAILABLE",
                                reason,
                                Accent::Amber,
                            );
                        }
                    }
                }
                CardAction::SendClipboardOnce => {
                    let read_result = if let Some(worker) = &clipboard_worker {
                        worker.read_once(Duration::from_millis(600))
                    } else {
                        Err(anyhow::anyhow!("clipboard sync is disabled for this session"))
                    };
                    match read_result {
                        Ok(maybe_text) => {
                            match clipboard.prepare_one_shot_send(maybe_text, &clipboard_gate) {
                                Ok((msg, bytes)) => {
                                    let _ = commands.try_send(msg);
                                    let sub = if clipboard.is_local_to_remote_enabled() {
                                        format!("Sent {bytes} bytes to remote clipboard")
                                    } else {
                                        format!(
                                            "Sent {bytes} bytes (one-shot; continuous local->remote remains OFF)"
                                        )
                                    };
                                    show_toast(
                                        &mut toast,
                                        "CLIPBOARD SENT TO REMOTE",
                                        sub,
                                        Accent::Blue,
                                    );
                                }
                                Err(OneShotError::Disabled) => {
                                    show_toast(
                                        &mut toast,
                                        "CLIPBOARD DISABLED",
                                        "Clipboard sync is disabled for this session",
                                        Accent::Amber,
                                    );
                                }
                                Err(OneShotError::ReadOnly) => {
                                    show_toast(
                                        &mut toast,
                                        "CLIPBOARD SEND BLOCKED",
                                        "Session is read-only (--no-input)",
                                        Accent::Amber,
                                    );
                                }
                                Err(OneShotError::Empty) => {
                                    show_toast(
                                        &mut toast,
                                        "CLIPBOARD EMPTY OR NON-TEXT",
                                        "Only UTF-8 text is supported (images/files ignored)",
                                        Accent::Amber,
                                    );
                                }
                                Err(OneShotError::TooLarge { bytes, max }) => {
                                    show_toast(
                                        &mut toast,
                                        "CLIPBOARD TOO LARGE",
                                        format!(
                                            "{} KB exceeds {} KB limit",
                                            bytes.div_ceil(1024),
                                            max / 1024
                                        ),
                                        Accent::Amber,
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            show_toast(
                                &mut toast,
                                "CLIPBOARD READ FAILED",
                                format!("Could not read local desktop clipboard: {e:#}"),
                                Accent::Amber,
                            );
                        }
                    }
                }
            }
            for canvas in canvases.values_mut() {
                canvas.overlay_hovered = None;
                canvas.overlay_pressed = None;
                canvas.window.set_pointer_hand(false);
                canvas.dirty = true;
            }
        }

        // 2b. Once initially (when no explicit selector was given), decide whether a single
        // remote monitor or the full multi-monitor layout fits the viewer's actual window size
        // and local monitor setup better.
        if auto_pick_pending && monitors_received {
            #[cfg(unix)]
            let drm_viewport = drm_presenter.as_ref().map(|drm| {
                let (dw, dh) = drm.size();
                (dw, dh, false)
            });
            #[cfg(windows)]
            let drm_viewport: Option<(u32, u32, bool)> = None;
            let ready_viewport = if let Some(vp) = drm_viewport {
                Some(vp)
            } else if let Some(canvas) = canvases.values().next() {
                let settled = last_configure_at
                    .is_some_and(|t| t.elapsed() >= Duration::from_millis(40))
                    || window_mapped_at
                        .is_some_and(|t| t.elapsed() >= Duration::from_millis(120));
                if settled {
                    let spans_multi = canvas.window.spans_multiple_monitors();
                    Some((canvas.window.width(), canvas.window.height(), spans_multi))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((vw, vh, spans_multi)) = ready_viewport {
                auto_pick_pending = false;
                let chosen = choose_initial_display_selection(&monitors, vw, vh, spans_multi);
                if chosen != active_selection {
                    if input_active {
                        let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));
                    }
                    let _ = commands.try_send(ClientMessage::SetSelection(chosen.clone()));
                    active_selection = chosen.clone();
                    if let Selection::Screen(ref name) = chosen {
                        let detail = monitors
                            .iter()
                            .find(|m| &m.title == name)
                            .map(|m| format!("{name} ({}x{})", m.width, m.height))
                            .unwrap_or_else(|| name.clone());
                        eprintln!(
                            "Auto-selected single display {detail} for {vw}x{vh} viewer ({} remote monitors available; use --layout or display switcher for all)",
                            monitors.len()
                        );
                        let hint = if hotkey_state.config.is_enabled() {
                            format!(
                                "{detail}  |  {} to switch",
                                hotkey_state.config.switcher_shortcut_hint()
                            )
                        } else {
                            detail
                        };
                        toast = Some(Toast::new_unlogged(
                            "AUTO-SELECTED DISPLAY",
                            hint,
                            Accent::Blue,
                        ));
                    }
                    for canvas in canvases.values_mut() {
                        canvas.dirty = true;
                    }
                } else if monitors.len() >= 2 {
                    let (lw, lh) = monitors_bounding_box(&monitors);
                    eprintln!(
                        "Auto-selected full layout ({} monitors, {lw}x{lh}) for {vw}x{vh} viewer",
                        monitors.len()
                    );
                }
            }
        }

        // 2e. Pause video decoding/rendering and host capture when all viewer windows are hidden,
        // minimized, on another workspace, or fully obscured; resume immediately on visibility.
        let any_visible = drm_presenter.is_some()
            || canvases.is_empty()
            || canvases.values().any(|c| c.visible);
        if let Some(gp) = &gamepad_worker {
            gp.set_focused(
                input_active
                    && any_visible
                    && window_focused
                    && matches!(modal, ModalOverlay::None),
            );
        }
        match stream_guard.update_visibility(any_visible, Instant::now()) {
            Some(true) => {
                decode_paused.store(true, Ordering::Release);
                if pause_video_supported {
                    let _ = commands.try_send(ClientMessage::SetVideoPaused { paused: true });
                }
            }
            Some(false) => {
                decode_paused.store(false, Ordering::Release);
                last_stalled_secs = None;
                if pause_video_supported {
                    let _ = commands.try_send(ClientMessage::SetVideoPaused { paused: false });
                } else {
                    for s in &sources {
                        let _ = commands.try_send(ClientMessage::Keyframe(s.id));
                    }
                }
                for canvas in canvases.values_mut() {
                    if canvas.visible {
                        canvas.dirty = true;
                    }
                }
            }
            None => (),
        }

        // 3. Pull the latest decoded frame(s) from the decoder mailbox and bind into the 3-slot ring.
        let ready: Vec<(u64, DecodedEntry)> = {
            let mut s = decode_shared.lock().unwrap();
            if let Some(err) = s.error.take() {
                bail!(err);
            }
            if let Some(t) = s.last_frame.take() {
                stream_guard.on_decoded_frame(t);
            }
            s.latest.drain().collect()
        };
        for (source_id, entry) in ready {
            if stats.decoder != entry.decoder_name {
                stats.decoder.clear();
                stats.decoder.push_str(entry.decoder_name);
            }
            stats
                .decoded_sizes
                .insert(source_id, [entry.width, entry.height]);
            #[cfg(unix)]
            if let Some(drm) = &mut drm_presenter {
                let present_start = Instant::now();
                let dma = match entry.dma {
                    Some(dma) => Ok(dma),
                    None if entry.frame.format() == Pixel::VAAPI => {
                        crate::graphics::export_frame(&entry.frame)
                    }
                    None => Err(anyhow::anyhow!("DRM scanout requires VAAPI DMA-BUF frame")),
                };
                match dma.and_then(|d| drm.present_dmabuf(&d)) {
                    Ok(()) => {
                        stats.gpu_frames += 1;
                        stats.rendered += 1;
                        present_time.record(present_start.elapsed());
                        session_duration.on_first_frame(Instant::now());
                    }
                    Err(e) => {
                        eprintln!("DRM scanout failed ({e:#}); dropping frame");
                        stats.presentation_drops += 1;
                    }
                }
                continue;
            }
            let canvas_id = if separate { source_id } else { 0 };
            if let Some(canvas) = canvases.get_mut(&canvas_id) {
                if !canvas.visible || stream_guard.is_paused() {
                    continue;
                }
                let upload_start = Instant::now();
                let need_current = current_gl_canvas != Some(canvas_id);
                let uploaded = canvas.upload(
                    source_id,
                    entry.frame,
                    entry.dma,
                    &export_vaapi_flag,
                    need_current,
                )?;
                current_gl_canvas = Some(canvas_id);
                match uploaded {
                    Upload::Gpu => stats.gpu_frames += 1,
                    Upload::Copy => stats.copied_frames += 1,
                    Upload::Busy => stats.presentation_drops += 1,
                }
                upload_time.record(upload_start.elapsed());
                if !matches!(uploaded, Upload::Busy) {
                    session_duration.on_first_frame(Instant::now());
                    canvas.dirty = true;
                }
            }
        }

        // 4. Refresh timed overlays (hold-cheatsheet, post-first-frame banner, toasts, stall) and present.
        let now = Instant::now();
        stream_guard.refresh_if_suppressed(sources.is_empty(), &host_status, now);
        let hold_cheatsheet_active = hotkey_state.hold_cheatsheet_active();
        if hold_cheatsheet_active != hold_cheatsheet_was_active {
            hold_cheatsheet_was_active = hold_cheatsheet_active;
            for canvas in canvases.values_mut() {
                canvas.dirty = true;
            }
        }
        if toast
            .as_ref()
            .is_some_and(|t| t.at.elapsed() >= TOAST_DURATION)
        {
            toast = None;
            for canvas in canvases.values_mut() {
                canvas.dirty = true;
            }
        }
        let post_connect_banner_active = hotkey_state.config.is_enabled()
            && session_duration
                .first_frame_at()
                .is_some_and(|t| t.elapsed() < POST_CONNECT_CHEATSHEET_DURATION);
        if post_connect_banner_active != post_connect_banner_was_active {
            post_connect_banner_was_active = post_connect_banner_active;
            for canvas in canvases.values_mut() {
                canvas.dirty = true;
            }
        }
        let stalled_secs = stream_guard.stalled_secs(sources.is_empty(), &host_status, now);
        if stalled_secs != last_stalled_secs {
            match (last_stalled_secs, stalled_secs) {
                (None, Some(secs)) => {
                    eprintln!("WARNING: video stream stalled ({secs}s without frames)");
                }
                (Some(_), None) => {
                    eprintln!("Video stream resumed");
                }
                _ => {}
            }
            last_stalled_secs = stalled_secs;
            for canvas in canvases.values_mut() {
                canvas.dirty = true;
            }
        }
        let modal_overlay = if hold_cheatsheet_active {
            Some(OverlaySpec::Cheatsheet {
                config: hotkey_state.config.clone(),
                hold_mode: true,
                query: String::new(),
                selected: 0,
            })
        } else {
            match &modal {
                ModalOverlay::None => None,
                ModalOverlay::Switcher { selected } => Some(OverlaySpec::Switcher {
                    monitors: monitors.clone(),
                    apps: apps.clone(),
                    active_selection: active_selection.clone(),
                    selected_idx: *selected,
                    fullscreen,
                    input_grabbed: grab_canvas.is_some(),
                    clipboard_direction: clipboard.direction(),
                    clipboard_can_send: clipboard.can_send_to_remote(),
                    mic_live: mic_capture.is_some(),
                    mic_can_send,
                    webcam_live: webcam_capture.is_some(),
                    webcam_can_send,
                }),
                ModalOverlay::Cheatsheet { query, selected } => Some(OverlaySpec::Cheatsheet {
                    config: hotkey_state.config.clone(),
                    hold_mode: false,
                    query: query.clone(),
                    selected: *selected,
                }),
                ModalOverlay::SendKeys { query, selected } => Some(OverlaySpec::SendKeys {
                    config: hotkey_state.config.clone(),
                    query: query.clone(),
                    selected: *selected,
                }),
            }
        };
        let top_banner = if let Some(ref t) = toast {
            Some(OverlaySpec::TopBanner {
                title: t.title.clone(),
                lines: if t.detail.is_empty() {
                    Vec::new()
                } else {
                    vec![t.detail.clone()]
                },
                accent: t.accent,
            })
        } else if post_connect_banner_active
            && !matches!(host_status, StreamStatus::ScreenLocked { .. })
        {
            let mut lines = hotkey_state.config.compact_cheatsheet_lines();
            lines.push(clipboard.direction().status_label().into());
            Some(OverlaySpec::TopBanner {
                title: format!("HOTKEYS ({})", hotkey_state.config.style.label()),
                lines,
                accent: Accent::Blue,
            })
        } else if mic_capture.is_some()
            && webcam_capture.is_some()
            && clipboard.direction() == ClipboardDirection::TwoWay
        {
            Some(OverlaySpec::CornerBadge {
                label: "MIC+CAM: LIVE + CLIP: 2-WAY  [CLICK TO STOP CAM]".into(),
                accent: Accent::Coral,
                action: CardAction::ToggleWebcam,
            })
        } else if mic_capture.is_some() && webcam_capture.is_some() {
            Some(OverlaySpec::CornerBadge {
                label: "MIC+CAM: LIVE  [CLICK TO STOP CAM]".into(),
                accent: Accent::Coral,
                action: CardAction::ToggleWebcam,
            })
        } else if webcam_capture.is_some() && clipboard.direction() == ClipboardDirection::TwoWay {
            Some(OverlaySpec::CornerBadge {
                label: "CAM: LIVE + CLIP: 2-WAY  [CLICK TO STOP CAM]".into(),
                accent: Accent::Coral,
                action: CardAction::ToggleWebcam,
            })
        } else if webcam_capture.is_some() {
            Some(OverlaySpec::CornerBadge {
                label: "CAM: LIVE  [CLICK TO STOP]".into(),
                accent: Accent::Coral,
                action: CardAction::ToggleWebcam,
            })
        } else if mic_capture.is_some() && clipboard.direction() == ClipboardDirection::TwoWay {
            Some(OverlaySpec::CornerBadge {
                label: "MIC: LIVE + CLIP: 2-WAY  [CLICK TO MUTE MIC]".into(),
                accent: Accent::Coral,
                action: CardAction::ToggleMic,
            })
        } else if mic_capture.is_some() {
            Some(OverlaySpec::CornerBadge {
                label: "MIC: LIVE  [CLICK TO MUTE]".into(),
                accent: Accent::Coral,
                action: CardAction::ToggleMic,
            })
        } else if clipboard.direction() == ClipboardDirection::TwoWay {
            Some(OverlaySpec::CornerBadge {
                label: "CLIP: TWO-WAY  [CLICK TO STOP]".into(),
                accent: Accent::Amber,
                action: CardAction::ToggleClipboardSend,
            })
        } else {
            None
        };
        for (&cid, canvas) in canvases.iter_mut() {
            if !canvas.visible || stream_guard.is_paused() {
                continue;
            }
            canvas.set_cursor_mode(input_active, request.local_isolated_input);
            if canvas.dirty {
                let present_start = Instant::now();
                let need_current = current_gl_canvas != Some(cid);
                canvas.draw(
                    &host_status,
                    stalled_secs,
                    modal_overlay.clone(),
                    top_banner.clone(),
                    &hotkey_state.config,
                    need_current,
                );
                current_gl_canvas = Some(cid);
                present_time.record(present_start.elapsed());
                stats.rendered += 1;
            }
        }

        let now = Instant::now();
        stream_guard.check_timeout(sources.is_empty(), &host_status, now)?;

        // 5. Block cleanly on X11 FDs + wakeup eventfd until the next real timer deadline
        // (1 Hz idle watchdog; decoded frames and X11 input wake poll() immediately).
        let already_pending = canvases.values().any(|c| c.window.has_pending_events());
        if already_pending {
            continue;
        }
        let mut timeout = Duration::from_secs(1);
        if let Some(remaining) =
            session_duration.remaining(sources.is_empty(), stream_guard.is_paused(), &host_status, now)
        {
            if remaining.is_zero() {
                break;
            }
            timeout = timeout.min(remaining);
        }
        if let Some(hold_rem) = hotkey_state.next_hold_deadline() {
            timeout = timeout.min(hold_rem);
        }
        if let Some(t) = &toast {
            timeout = timeout.min(TOAST_DURATION.saturating_sub(t.at.elapsed()));
        }
        if post_connect_banner_active
            && let Some(first) = session_duration.first_frame_at()
        {
            timeout = timeout.min(POST_CONNECT_CHEATSHEET_DURATION.saturating_sub(first.elapsed()));
        }
        if auto_pick_pending && monitors_received {
            let settle_rem = last_configure_at
                .map(|t| Duration::from_millis(40).saturating_sub(t.elapsed()))
                .or_else(|| {
                    window_mapped_at.map(|t| Duration::from_millis(120).saturating_sub(t.elapsed()))
                });
            if let Some(rem) = settle_rem {
                timeout = timeout.min(rem.max(Duration::from_millis(1)));
            }
        }
        if let Some(guard_rem) = stream_guard.next_deadline(sources.is_empty(), &host_status, now) {
            timeout = timeout.min(guard_rem);
        }
        #[cfg(unix)]
        {
            let timeout_ms = timeout.as_millis().clamp(1, 1000) as i32;
            pollfds.clear();
            pollfds.push(libc::pollfd {
                fd: wake.raw(),
                events: libc::POLLIN,
                revents: 0,
            });
            for canvas in canvases.values() {
                pollfds.push(libc::pollfd {
                    fd: canvas.window.connection_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            unsafe {
                let _ = libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, timeout_ms);
            }
        }
        #[cfg(windows)]
        {
            wake.wait(timeout.clamp(Duration::from_millis(1), Duration::from_secs(1)));
        }
    }

    if let Some(gid) = grab_canvas.take()
        && let Some(canvas) = canvases.get_mut(&gid)
    {
        canvas.window.ungrab_input();
    }
    if let Some(canvas) = canvases.values().next() {
        stats.last_display_pixel = canvas.sample();
    }
    stats.presentation_sizes = canvases
        .iter()
        .map(|(id, canvas)| (*id, [canvas.window.width(), canvas.window.height()]))
        .collect();
    let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));

    {
        let s = decode_shared.lock().unwrap();
        stats.frames = s.decoded_frames;
        stats.recovery_requests = s.recovery_requests;
        stats.video_bytes = s.video_bytes;
        stats.decode_ms_total = s.decode_ms_total;
        stats.decode_timing = s.decode_samples.summary();
        if !s.decoder_name.is_empty() {
            stats.decoder = s.decoder_name.to_owned();
        }
        for (&id, &size) in &s.decoded_sizes {
            stats.decoded_sizes.insert(id, size);
        }
    }
    stats.seconds = session_duration.elapsed_seconds(Instant::now());
    stats.upload_timing = upload_time.summary();
    stats.present_timing = present_time.summary();
    stats.active_sources = sources.len();
    Ok(stats)
}

struct Toast {
    title: String,
    detail: String,
    accent: Accent,
    at: Instant,
}

impl Toast {
    fn new_unlogged(title: impl Into<String>, detail: impl Into<String>, accent: Accent) -> Self {
        Self {
            title: title.into(),
            detail: detail.into(),
            accent,
            at: Instant::now(),
        }
    }

    fn format_log(title: &str, detail: &str) -> String {
        if detail.is_empty() {
            title.to_owned()
        } else {
            format!("{title}: {detail}")
        }
    }
}

fn show_toast(
    slot: &mut Option<Toast>,
    title: impl Into<String>,
    detail: impl Into<String>,
    accent: Accent,
) {
    let title = title.into();
    let detail = detail.into();
    eprintln!("{}", Toast::format_log(&title, &detail));
    *slot = Some(Toast {
        title,
        detail,
        accent,
        at: Instant::now(),
    });
}

fn show_selection_toast(slot: &mut Option<Toast>, selection: &Selection, monitors: &[Source]) {
    let (title, detail) = selection_toast_text(selection, monitors);
    show_toast(slot, title, detail, Accent::Blue);
}

fn hotkey_to_card_action(
    action: HotkeyAction,
    monitors: &[Source],
    active_selection: &Selection,
    toast: &mut Option<Toast>,
) -> Option<CardAction> {
    match action {
        HotkeyAction::SwitchMonitor(index) => {
            if let Some(m) = monitors.get(index) {
                Some(CardAction::SwitchSelection(Selection::Screen(
                    m.title.clone(),
                )))
            } else {
                show_toast(
                    toast,
                    format!("MONITOR {} UNAVAILABLE", index + 1),
                    format!("Host reports {} connected monitor(s)", monitors.len()),
                    Accent::Amber,
                );
                None
            }
        }
        HotkeyAction::SwitchLayout => Some(CardAction::SwitchSelection(Selection::Layout)),
        HotkeyAction::CycleMonitor(delta) => {
            if monitors.is_empty() {
                show_toast(
                    toast,
                    "NO MONITORS AVAILABLE",
                    "Host reported no RandR monitors",
                    Accent::Amber,
                );
                return None;
            }
            let current = match active_selection {
                Selection::Screen(name) => monitors.iter().position(|m| m.title == *name),
                _ => None,
            };
            let next = match current {
                Some(idx) => {
                    let len = monitors.len() as isize;
                    ((idx as isize + delta as isize).rem_euclid(len)) as usize
                }
                None => {
                    if delta < 0 {
                        monitors.len() - 1
                    } else {
                        0
                    }
                }
            };
            Some(CardAction::SwitchSelection(Selection::Screen(
                monitors[next].title.clone(),
            )))
        }
        HotkeyAction::ToggleSwitcher => Some(CardAction::ToggleSwitcher),
        HotkeyAction::ToggleCheatsheet => Some(CardAction::ToggleCheatsheet),
        HotkeyAction::OpenSendKeys => Some(CardAction::ToggleSendKeys),
        HotkeyAction::ToggleFullscreen => Some(CardAction::ToggleFullscreen),
        HotkeyAction::ToggleGrab => Some(CardAction::ToggleGrab),
        HotkeyAction::ToggleInput => Some(CardAction::ToggleInput),
        HotkeyAction::ToggleClipboardSend => Some(CardAction::ToggleClipboardSend),
        HotkeyAction::SendClipboardOnce => Some(CardAction::SendClipboardOnce),
        HotkeyAction::ToggleMic => Some(CardAction::ToggleMic),
        HotkeyAction::ToggleWebcam => Some(CardAction::ToggleWebcam),
        HotkeyAction::Quit => Some(CardAction::CloseViewer),
    }
}

fn selection_toast_text(selection: &Selection, monitors: &[Source]) -> (String, String) {
    match selection {
        Selection::Screen(name) => {
            if let Some((i, m)) = monitors.iter().enumerate().find(|(_, m)| m.title == *name) {
                (
                    format!("DISPLAY: {}  [{}/{}]", m.title, i + 1, monitors.len()),
                    format!("{}x{} at ({}, {})", m.width, m.height, m.x, m.y),
                )
            } else {
                (format!("DISPLAY: {name}"), String::new())
            }
        }
        Selection::Layout => {
            let sub = if !monitors.is_empty() {
                format!("All {} monitors", monitors.len())
            } else {
                "Full X11 desktop layout".into()
            };
            ("FULL LAYOUT".into(), sub)
        }
        Selection::Window(id) => (format!("WINDOW 0x{id:x}"), String::new()),
        Selection::App(app) => (format!("APP: {app}"), String::new()),
    }
}

fn viewport_fill(src_w: u32, src_h: u32, view_w: u32, view_h: u32) -> (f64, f64) {
    let sw = f64::from(src_w.max(1));
    let sh = f64::from(src_h.max(1));
    let vw = f64::from(view_w.max(1));
    let vh = f64::from(view_h.max(1));
    let scale = (vw / sw).min(vh / sh);
    let fill = (sw * scale * sh * scale) / (vw * vh);
    (fill, scale)
}

fn monitors_bounding_box(monitors: &[Source]) -> (u32, u32) {
    let min_x = monitors.iter().map(|m| i64::from(m.x)).min().unwrap_or(0);
    let min_y = monitors.iter().map(|m| i64::from(m.y)).min().unwrap_or(0);
    let max_x = monitors
        .iter()
        .map(|m| i64::from(m.x) + i64::from(m.width))
        .max()
        .unwrap_or(1);
    let max_y = monitors
        .iter()
        .map(|m| i64::from(m.y) + i64::from(m.height))
        .max()
        .unwrap_or(1);
    (
        (max_x - min_x).max(1) as u32,
        (max_y - min_y).max(1) as u32,
    )
}

fn window_spans_multiple_monitors(
    win_rect: (i32, i32, u32, u32),
    local_monitors: &[Source],
) -> bool {
    if local_monitors.len() < 2 {
        return false;
    }
    let (wx, wy, ww, wh) = win_rect;
    let wx1 = i64::from(wx);
    let wy1 = i64::from(wy);
    let wx2 = wx1 + i64::from(ww.max(1));
    let wy2 = wy1 + i64::from(wh.max(1));
    let min_overlap_w = (i64::from(ww) / 10).max(1);
    let min_overlap_h = (i64::from(wh) / 10).max(1);
    let covered = local_monitors
        .iter()
        .filter(|m| {
            let mx1 = i64::from(m.x);
            let my1 = i64::from(m.y);
            let mx2 = mx1 + i64::from(m.width);
            let my2 = my1 + i64::from(m.height);
            let ow = wx2.min(mx2) - wx1.max(mx1);
            let oh = wy2.min(my2) - wy1.max(my1);
            ow >= min_overlap_w && oh >= min_overlap_h
        })
        .count();
    covered >= 2
}

/// Choose once at startup whether to show a single remote monitor (`Selection::Screen`)
/// or the full multi-monitor layout (`Selection::Layout`) based on the viewer's initial
/// window dimensions and whether it spans multiple local monitors.
fn choose_initial_display_selection(
    remote_monitors: &[Source],
    view_w: u32,
    view_h: u32,
    spans_multiple_local_monitors: bool,
) -> Selection {
    if remote_monitors.len() <= 1 || view_w == 0 || view_h == 0 {
        return Selection::Layout;
    }
    let (layout_w, layout_h) = monitors_bounding_box(remote_monitors);
    let (layout_fill, layout_scale) = viewport_fill(layout_w, layout_h, view_w, view_h);

    let best_single = remote_monitors
        .iter()
        .max_by(|a, b| {
            let (fa, _) = viewport_fill(a.width, a.height, view_w, view_h);
            let (fb, _) = viewport_fill(b.width, b.height, view_w, view_h);
            let sa = fa + if a.primary { 0.06 } else { 0.0 };
            let sb = fb + if b.primary { 0.06 } else { 0.0 };
            sa.total_cmp(&sb)
                .then_with(|| {
                    (u64::from(a.width) * u64::from(a.height))
                        .cmp(&(u64::from(b.width) * u64::from(b.height)))
                })
                .then_with(|| (b.x, b.y).cmp(&(a.x, a.y)))
        })
        .unwrap();
    let (single_fill, _) = viewport_fill(best_single.width, best_single.height, view_w, view_h);

    let prefer_layout = (spans_multiple_local_monitors && layout_fill >= 0.70)
        || layout_fill > single_fill * 1.25
        || (layout_fill >= single_fill * 0.95 && layout_scale >= 0.45);
    if prefer_layout {
        Selection::Layout
    } else {
        Selection::Screen(best_single.title.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idr_cooldown_backs_off_cleanly_under_sustained_loss() {
        assert_eq!(idr_cooldown(0), Duration::from_millis(100));
        assert_eq!(idr_cooldown(1), Duration::from_millis(200));
        assert_eq!(idr_cooldown(2), Duration::from_millis(350));
        assert_eq!(idr_cooldown(3), Duration::from_millis(500));
        assert_eq!(idr_cooldown(10), Duration::from_millis(500));
    }

    #[test]
    fn color_params_detects_bt2020_hdr10_and_sdr_matrices() {
        let mut frame = frame::Video::empty();
        unsafe {
            (*frame.as_mut_ptr()).colorspace =
                ffmpeg_next::ffi::AVColorSpace::AVCOL_SPC_BT2020_NCL;
            (*frame.as_mut_ptr()).color_trc =
                ffmpeg_next::ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084;
            (*frame.as_mut_ptr()).color_range = ffmpeg_next::ffi::AVColorRange::AVCOL_RANGE_MPEG;
        }
        let (mat, off, hdr) = color_params(&frame);
        assert!(hdr);
        assert!((mat[6] - 1.678674).abs() < 1e-4);
        assert!((off[0] - 16.0 / 255.0).abs() < 1e-5);

        unsafe {
            (*frame.as_mut_ptr()).colorspace = ffmpeg_next::ffi::AVColorSpace::AVCOL_SPC_BT709;
            (*frame.as_mut_ptr()).color_trc =
                ffmpeg_next::ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
        }
        let (mat709, _, hdr709) = color_params(&frame);
        assert!(!hdr709);
        assert!((mat709[6] - 1.792741).abs() < 1e-4);
    }

    fn monitor(id: u64, title: &str, x: i32, y: i32, w: u32, h: u32, primary: bool) -> Source {
        Source {
            id,
            title: title.into(),
            app: String::new(),
            kind: "screen".into(),
            x,
            y,
            width: w,
            height: h,
            parent: None,
            primary,
            refresh_hz: None,
        }
    }

    #[test]
    fn initial_display_auto_pick_matches_single_vs_multi_screen_geometries() {
        // 1. Single remote monitor always keeps Layout.
        let one = vec![monitor(1, "DP-0", 0, 0, 3840, 2160, true)];
        assert_eq!(
            choose_initial_display_selection(&one, 1920, 1080, false),
            Selection::Layout
        );

        // 2. Dual 4K side-by-side (7680x2160) on a 16:9 laptop/window picks primary single monitor.
        let dual_4k = vec![
            monitor(1, "DP-0", 0, 0, 3840, 2160, false),
            monitor(2, "DP-2", 3840, 0, 3840, 2160, true),
        ];
        assert_eq!(
            choose_initial_display_selection(&dual_4k, 1920, 1080, false),
            Selection::Screen("DP-2".into())
        );
        assert_eq!(
            choose_initial_display_selection(&dual_4k, 1280, 720, false),
            Selection::Screen("DP-2".into())
        );
        assert_eq!(
            choose_initial_display_selection(&dual_4k, 3840, 2160, false),
            Selection::Screen("DP-2".into())
        );

        // 3. Dual 4K / dual 1440p on a 32:9 ultrawide viewer picks full multi-screen Layout.
        assert_eq!(
            choose_initial_display_selection(&dual_4k, 5120, 1440, false),
            Selection::Layout
        );
        let dual_1440p = vec![
            monitor(1, "DP-0", 0, 0, 2560, 1440, true),
            monitor(2, "DP-1", 2560, 0, 2560, 1440, false),
        ];
        assert_eq!(
            choose_initial_display_selection(&dual_1440p, 3840, 1080, false),
            Selection::Layout
        );

        // 4. Asymmetric landscape + vertical monitors match viewer orientation.
        let mixed = vec![
            monitor(1, "DP-0", 0, 0, 1920, 1080, true),
            monitor(2, "HDMI-0", 1920, 0, 1080, 1920, false),
        ];
        assert_eq!(
            choose_initial_display_selection(&mixed, 1080, 1920, false),
            Selection::Screen("HDMI-0".into())
        );
        assert_eq!(
            choose_initial_display_selection(&mixed, 1920, 1080, false),
            Selection::Screen("DP-0".into())
        );

        // 5. Stacked dual 1080p (1920x2160): Layout on tall/square viewer, single on landscape.
        let stacked = vec![
            monitor(1, "DP-0", 0, 0, 1920, 1080, true),
            monitor(2, "DP-1", 0, 1080, 1920, 1080, false),
        ];
        assert_eq!(
            choose_initial_display_selection(&stacked, 1080, 1200, false),
            Selection::Layout
        );
        assert_eq!(
            choose_initial_display_selection(&stacked, 1920, 1080, false),
            Selection::Screen("DP-0".into())
        );

        // 6. Multi-monitor spanning detection ignores 2px border spillover, detects real span.
        let local_dual = vec![
            monitor(10, "eDP-1", 0, 0, 1920, 1080, true),
            monitor(11, "DP-1", 1920, 0, 1920, 1080, false),
        ];
        assert!(!window_spans_multiple_monitors((0, 0, 1922, 1080), &local_dual));
        assert!(window_spans_multiple_monitors((0, 0, 3840, 1080), &local_dual));
        assert_eq!(
            choose_initial_display_selection(&dual_1440p, 3840, 1080, true),
            Selection::Layout
        );
    }

    #[test]
    fn screen_locked_shows_live_non_blocking_banner_when_frames_arrive() {
        let hotkeys = HotkeyConfig::default();
        let locked = StreamStatus::ScreenLocked {
            locker: "i3lock".into(),
        };

        // Once frames are present, live lock-screen video stays visible & interactive.
        let spec = resolve_canvas_overlay(&locked, true, None, None, None, Some("DP-0"), &hotkeys, true)
            .expect("lock banner should display");
        assert!(!spec.is_opaque_full(), "lock banner must not hide live video");
        assert!(
            !spec.blocks_remote_input(),
            "lock banner must let keyboard and pointer unlock the host"
        );
        match spec {
            OverlaySpec::TopBanner { title, lines, accent } => {
                assert_eq!(title, "HOST SCREEN LOCKED");
                assert_eq!(accent, Accent::Amber);
                assert!(lines[0].contains("i3lock"));
                assert!(lines[0].contains("type or click to unlock"));
            }
            other => panic!("expected TopBanner, got {other:?}"),
        }

        // Read-only mode tells the user input is read-only.
        let ro = resolve_canvas_overlay(&locked, true, None, None, None, Some("DP-0"), &hotkeys, false)
            .unwrap();
        if let OverlaySpec::TopBanner { lines, .. } = ro {
            assert!(lines[0].contains("input is read-only"));
        } else {
            panic!("expected TopBanner");
        }

        // Before the first frame arrives, show the opaque status card with WAKE SCREEN button.
        let pre_frame = resolve_canvas_overlay(
            &locked,
            false,
            None,
            None,
            None,
            Some("DP-0"),
            &hotkeys,
            true,
        )
        .unwrap();
        assert!(pre_frame.is_opaque_full());
        assert!(pre_frame.blocks_remote_input());

        // An explicit toast temporarily overrides the lock banner without blocking video.
        let toast = OverlaySpec::TopBanner {
            title: "INPUT GRABBED".into(),
            lines: Vec::new(),
            accent: Accent::Blue,
        };
        let with_toast = resolve_canvas_overlay(
            &locked,
            true,
            None,
            None,
            Some(toast.clone()),
            Some("DP-0"),
            &hotkeys,
            true,
        );
        assert_eq!(with_toast, Some(toast));

        // DisplayAsleep still renders the opaque wake card until DPMS wakes up.
        let asleep = resolve_canvas_overlay(
            &StreamStatus::DisplayAsleep,
            true,
            None,
            None,
            None,
            Some("DP-0"),
            &hotkeys,
            true,
        )
        .unwrap();
        assert!(asleep.is_opaque_full());
    }

    #[test]
    fn viewer_writer_gate_blocks_host_to_guest_clipboard_by_default_and_allows_explicit_opt_in() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (client_write, mut server_read) = tokio::io::duplex(64 * 1024);
            let (tx, rx) = mpsc::channel(16);
            let gate = Arc::new(ClipboardSendGate::new());
            let mic_gate = Arc::new(audio::MicSendGate::new());
            let webcam_gate = Arc::new(webcam::WebcamSendGate::new());
            let writer_task = tokio::spawn(run_outbound_writer(
                client_write,
                rx,
                gate.clone(),
                mic_gate.clone(),
                webcam_gate.clone(),
            ));

            // 1. Default state: outbound host->guest clipboard and un-gated mic/webcam enable MUST be
            //    dropped before the wire.
            tx.send(ClientMessage::Clipboard {
                text: ClipboardText::new("host-secret-password".into()).unwrap(),
            })
            .await
            .unwrap();
            tx.send(ClientMessage::SetMic { enabled: true }).await.unwrap();
            tx.send(ClientMessage::SetWebcam {
                enabled: true,
                width: 640,
                height: 480,
                fps: 30,
            })
            .await
            .unwrap();
            tx.send(ClientMessage::Keyframe(1)).await.unwrap();
            let first: ClientMessage = read_message(&mut server_read).await.unwrap();
            assert!(
                matches!(first, ClientMessage::Keyframe(1)),
                "expected blocked clipboard/mic/webcam to never reach wire, got {first:?}"
            );

            // 1b. Explicit mic opt-in allows SetMic(true) and SetMic(false) to reach wire.
            mic_gate.set_enabled(true);
            tx.send(ClientMessage::SetMic { enabled: true }).await.unwrap();
            let mic_on: ClientMessage = read_message(&mut server_read).await.unwrap();
            assert!(
                matches!(mic_on, ClientMessage::SetMic { enabled: true }),
                "expected opted-in SetMic(true), got {mic_on:?}"
            );
            mic_gate.set_enabled(false);
            tx.send(ClientMessage::SetMic { enabled: false }).await.unwrap();
            let mic_off: ClientMessage = read_message(&mut server_read).await.unwrap();
            assert!(
                matches!(mic_off, ClientMessage::SetMic { enabled: false }),
                "expected SetMic(false), got {mic_off:?}"
            );

            // 1c. Explicit webcam opt-in allows SetWebcam(true) and SetWebcam(false) to reach wire.
            webcam_gate.set_enabled(true);
            tx.send(ClientMessage::SetWebcam {
                enabled: true,
                width: 1280,
                height: 720,
                fps: 30,
            })
            .await
            .unwrap();
            let cam_on: ClientMessage = read_message(&mut server_read).await.unwrap();
            assert!(
                matches!(
                    cam_on,
                    ClientMessage::SetWebcam {
                        enabled: true,
                        width: 1280,
                        height: 720,
                        fps: 30
                    }
                ),
                "expected opted-in SetWebcam(true), got {cam_on:?}"
            );
            webcam_gate.set_enabled(false);
            tx.send(ClientMessage::SetWebcam {
                enabled: false,
                width: 0,
                height: 0,
                fps: 0,
            })
            .await
            .unwrap();
            let cam_off: ClientMessage = read_message(&mut server_read).await.unwrap();
            assert!(
                matches!(cam_off, ClientMessage::SetWebcam { enabled: false, .. }),
                "expected SetWebcam(false), got {cam_off:?}"
            );

            // 2. Explicit one-shot permit sends exactly ONE clipboard message, then blocks again.
            gate.grant_one_shot();
            tx.send(ClientMessage::Clipboard {
                text: ClipboardText::new("explicit-once".into()).unwrap(),
            })
            .await
            .unwrap();
            tx.send(ClientMessage::Clipboard {
                text: ClipboardText::new("must-not-leak-second".into()).unwrap(),
            })
            .await
            .unwrap();
            tx.send(ClientMessage::Keyframe(2)).await.unwrap();
            let second: ClientMessage = read_message(&mut server_read).await.unwrap();
            assert!(
                matches!(second, ClientMessage::Clipboard { ref text } if text.as_str() == "explicit-once"),
                "expected one-shot clipboard message, got {second:?}"
            );
            let third: ClientMessage = read_message(&mut server_read).await.unwrap();
            assert!(
                matches!(third, ClientMessage::Keyframe(2)),
                "expected second clipboard after one-shot to be dropped, got {third:?}"
            );

            // 3. Explicit per-session opt-in enables continuous send, and toggling off blocks again.
            gate.set_continuous(true);
            tx.send(ClientMessage::Clipboard {
                text: ClipboardText::new("continuous-two-way".into()).unwrap(),
            })
            .await
            .unwrap();
            let fourth: ClientMessage = read_message(&mut server_read).await.unwrap();
            assert!(
                matches!(fourth, ClientMessage::Clipboard { ref text } if text.as_str() == "continuous-two-way"),
                "expected continuous clipboard message, got {fourth:?}"
            );

            gate.set_continuous(false);
            tx.send(ClientMessage::Clipboard {
                text: ClipboardText::new("secret-after-disable".into()).unwrap(),
            })
            .await
            .unwrap();
            tx.send(ClientMessage::Stop).await.unwrap();
            let fifth: ClientMessage = read_message(&mut server_read).await.unwrap();
            assert!(
                matches!(fifth, ClientMessage::Stop),
                "expected clipboard after disabling continuous mode to be dropped, got {fifth:?}"
            );

            drop(tx);
            writer_task.await.unwrap();
        });
    }

    #[test]
    fn decode_worker_skips_decoding_and_recycles_buffers_while_paused() {
        let (decode_tx, decode_rx) = std::sync::mpsc::sync_channel::<DecodeEvent>(8);
        let (recycle_tx, recycle_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<ClientMessage>(8);
        let shared = Arc::new(Mutex::new(DecodeShared::default()));
        let pref = Arc::new(AtomicU8::new(encode_pref(DecodePreference::Software)));
        let export_flag = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(WakeFd::new().unwrap());
        let paused = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));

        let shared_w = shared.clone();
        let stop_w = stop.clone();
        let handle = std::thread::spawn(move || {
            decode_worker(
                decode_rx,
                recycle_tx,
                shared_w,
                pref,
                export_flag,
                cmd_tx,
                wake,
                paused,
                stop_w,
            );
        });

        decode_tx.send(DecodeEvent::Sources(vec![1])).unwrap();
        decode_tx
            .send(DecodeEvent::Frame {
                source: 1,
                sequence: 1,
                key: true,
                data: vec![0xaa; 64],
            })
            .unwrap();
        decode_tx.send(DecodeEvent::Loss(1)).unwrap();
        drop(decode_tx);
        handle.join().unwrap();

        let recycled = recycle_rx.try_recv().expect("frame buffer must be recycled while paused");
        assert_eq!(recycled.len(), 64);
        assert_eq!(shared.lock().unwrap().decoded_frames, 0);
        assert!(
            cmd_rx.try_recv().is_err(),
            "paused decoder must not send keyframe recovery requests"
        );
    }

    #[test]
    fn video_stream_guard_survives_long_pause_resume_with_stale_decoder_timestamp() {
        let t0 = Instant::now();
        let mut guard = VideoStreamGuard::new(t0);
        let mut shared = DecodeShared::default();

        // Active frame decoded at t0 + 1s.
        let frame_t = t0 + Duration::from_secs(1);
        shared.last_frame = Some(frame_t);
        if let Some(t) = shared.last_frame.take() {
            guard.on_decoded_frame(t);
        }

        // Viewer hidden at t0 + 2s; debounce completes at t0 + 2.25s.
        assert_eq!(guard.update_visibility(false, t0 + Duration::from_secs(2)), None);
        assert_eq!(
            guard.update_visibility(false, t0 + Duration::from_millis(2250)),
            Some(true)
        );
        assert!(guard.is_paused());

        // Hidden for 5 minutes with no frames arriving (and simulate a stale pre-pause timestamp
        // still sitting in `DecodeShared` right as the viewer wakes up).
        let t_hidden = t0 + Duration::from_secs(120);
        guard.refresh_if_suppressed(false, &StreamStatus::Active, t_hidden);
        assert_eq!(guard.stalled_secs(false, &StreamStatus::Active, t_hidden), None);
        assert!(guard.check_timeout(false, &StreamStatus::Active, t_hidden).is_ok());

        let t_resume = t0 + Duration::from_secs(302);
        shared.last_frame = Some(frame_t); // stale pre-pause timestamp
        assert_eq!(guard.update_visibility(true, t_resume), Some(false));
        assert!(!guard.is_paused());
        if let Some(t) = shared.last_frame.take() {
            guard.on_decoded_frame(t);
        }
        guard.refresh_if_suppressed(false, &StreamStatus::Active, t_resume);
        // Must NOT immediately trip the 30s timeout or 2s stall banner on resume.
        assert_eq!(guard.stalled_secs(false, &StreamStatus::Active, t_resume), None);
        assert!(
            guard.check_timeout(false, &StreamStatus::Active, t_resume).is_ok(),
            "resuming after >30s hidden must not trigger false 30s timeout"
        );

        // If a genuine stall happens AFTER resume, stall appears at +2s and timeout at +30s.
        assert_eq!(
            guard.stalled_secs(false, &StreamStatus::Active, t_resume + Duration::from_secs(2)),
            Some(2)
        );
        assert!(
            guard
                .check_timeout(false, &StreamStatus::Active, t_resume + Duration::from_secs(29))
                .is_ok()
        );
        assert!(
            guard
                .check_timeout(false, &StreamStatus::Active, t_resume + Duration::from_secs(30))
                .is_err()
        );
    }

    #[test]
    fn video_stream_guard_survives_long_lock_empty_sources_and_selection_switch() {
        let t0 = Instant::now();
        let mut guard = VideoStreamGuard::new(t0);
        let stale_frame_t = t0 + Duration::from_secs(1);
        guard.on_decoded_frame(stale_frame_t);

        // 1. Host screen locked for 2 minutes, then unlocked while stale timestamp arrives.
        let locked = StreamStatus::ScreenLocked {
            locker: "i3lock".into(),
        };
        let t_lock = t0 + Duration::from_secs(121);
        guard.refresh_if_suppressed(false, &locked, t_lock);
        assert!(guard.check_timeout(false, &locked, t_lock).is_ok());
        guard.on_decoded_frame(stale_frame_t);
        assert_eq!(guard.stalled_secs(false, &StreamStatus::Active, t_lock), None);
        assert!(guard.check_timeout(false, &StreamStatus::Active, t_lock).is_ok());

        // 2. Sources become empty for 2 minutes (e.g. closed window), then a new source appears.
        let t_empty = t_lock + Duration::from_secs(120);
        guard.refresh_if_suppressed(true, &StreamStatus::Active, t_empty);
        guard.on_decoded_frame(stale_frame_t);
        assert_eq!(guard.stalled_secs(false, &StreamStatus::Active, t_empty), None);
        assert!(guard.check_timeout(false, &StreamStatus::Active, t_empty).is_ok());

        // 3. Selection switch after 25s without frames resets watchdog cleanly despite stale frame.
        let t_switch = t_empty + Duration::from_secs(25);
        guard.touch(t_switch);
        guard.on_decoded_frame(stale_frame_t);
        assert_eq!(guard.stalled_secs(false, &StreamStatus::Active, t_switch), None);
        assert!(
            guard
                .check_timeout(false, &StreamStatus::Active, t_switch + Duration::from_secs(10))
                .is_ok()
        );
    }

    #[test]
    fn video_stream_guard_debounce_ignores_brief_visibility_flicker() {
        let t0 = Instant::now();
        let mut guard = VideoStreamGuard::new(t0);

        // Hide for 100 ms (< 200 ms debounce), then show again -> never pauses.
        assert_eq!(guard.update_visibility(false, t0 + Duration::from_millis(10)), None);
        let rem = guard
            .next_deadline(false, &StreamStatus::Active, t0 + Duration::from_millis(60))
            .unwrap();
        assert_eq!(rem, Duration::from_millis(150));
        assert_eq!(guard.update_visibility(true, t0 + Duration::from_millis(110)), None);
        assert!(!guard.is_paused());
    }

    #[test]
    fn video_stream_guard_randomized_multi_feature_invariants() {
        // Deterministic PRNG exercising 2,000 interleaved visibility, host-status, source-empty,
        // stale-frame, fresh-frame, selection-switch, and multi-minute time-jump events.
        let mut seed: u64 = 0x51a7_cafe_d00d_beef;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let mut now = Instant::now();
        let mut guard = VideoStreamGuard::new(now);
        let mut any_visible = true;
        let mut sources_empty = false;
        let mut host_status = StreamStatus::Active;
        let mut last_oracle_reset = now;
        let mut last_decoded_frame: Option<Instant> = None;

        for step in 0..2000 {
            let dt_ms = match next_u64() % 6 {
                0 => 50,
                1 => 250,
                2 => 1_000,
                3 => 5_000,
                4 => 35_000,
                _ => 180_000,
            };
            now += Duration::from_millis(dt_ms);

            // While suppressed before this tick's state changes, oracle stays refreshed up to `now`.
            let was_suppressed = guard.is_suppressed(sources_empty, &host_status);
            if was_suppressed {
                guard.refresh_if_suppressed(sources_empty, &host_status, now);
                last_oracle_reset = now;
            }

            // Apply random feature event(s).
            match next_u64() % 7 {
                0 => {
                    any_visible = !any_visible;
                }
                1 => {
                    sources_empty = !sources_empty;
                    if sources_empty {
                        guard.touch(now);
                        last_oracle_reset = now;
                    }
                }
                2 => {
                    host_status = match next_u64() % 4 {
                        0 => StreamStatus::Active,
                        1 => StreamStatus::ScreenLocked {
                            locker: "locker".into(),
                        },
                        2 => StreamStatus::DisplayAsleep,
                        _ => StreamStatus::MirrorGuardPaused,
                    };
                    if !matches!(host_status, StreamStatus::Active) {
                        guard.touch(now);
                        last_oracle_reset = now;
                    }
                }
                3 => {
                    // Fresh decoded frame at `now`.
                    last_decoded_frame = Some(now);
                    guard.on_decoded_frame(now);
                    last_oracle_reset = now;
                }
                4 => {
                    // Out-of-order / stale pre-pause decoded frame timestamp (must NEVER regress).
                    if let Some(stale) = last_decoded_frame {
                        guard.on_decoded_frame(stale);
                    }
                }
                5 => {
                    // Explicit user action / selection switch.
                    guard.touch(now);
                    last_oracle_reset = now;
                }
                _ => (),
            }

            if let Some(_transition) = guard.update_visibility(any_visible, now) {
                last_oracle_reset = now;
            }
            guard.refresh_if_suppressed(sources_empty, &host_status, now);
            if guard.is_suppressed(sources_empty, &host_status) {
                last_oracle_reset = now;
            }

            let suppressed = guard.is_suppressed(sources_empty, &host_status);
            let active_idle = now.saturating_duration_since(last_oracle_reset);
            let stall = guard.stalled_secs(sources_empty, &host_status, now);
            let timeout_res = guard.check_timeout(sources_empty, &host_status, now);

            if suppressed {
                assert_eq!(stall, None, "step {step}: suppressed stream must never show stall");
                assert!(
                    timeout_res.is_ok(),
                    "step {step}: suppressed stream must never time out"
                );
            } else {
                assert_eq!(
                    stall.is_some(),
                    active_idle >= VIDEO_STALL_THRESHOLD,
                    "step {step}: stall mismatch for active_idle={active_idle:?}"
                );
                assert_eq!(
                    timeout_res.is_err(),
                    active_idle >= VIDEO_TIMEOUT_THRESHOLD,
                    "step {step}: timeout mismatch for active_idle={active_idle:?}"
                );
            }
        }
    }

    #[test]
    fn toast_log_formatting_preserves_full_detail() {
        assert_eq!(
            Toast::format_log("FULLSCREEN: ON", ""),
            "FULLSCREEN: ON"
        );
        assert_eq!(
            Toast::format_log(
                "MICROPHONE UNAVAILABLE ON HOST",
                "no virtual microphone output device found (install VB-Cable)"
            ),
            "MICROPHONE UNAVAILABLE ON HOST: no virtual microphone output device found (install VB-Cable)"
        );

        let mut slot = None;
        show_toast(
            &mut slot,
            "MICROPHONE UNAVAILABLE ON HOST",
            "exact error text",
            Accent::Amber,
        );
        let t = slot.expect("toast stored");
        assert_eq!(t.title, "MICROPHONE UNAVAILABLE ON HOST");
        assert_eq!(t.detail, "exact error text");
        assert_eq!(t.accent, Accent::Amber);
    }

    #[test]
    fn canvas_format_title_preserves_clipboard_mic_and_grab_indicators_together() {
        assert_eq!(
            Canvas::format_title(
                "IrohView",
                ClipboardDirection::RemoteToLocalOnly,
                false,
                false,
                false
            ),
            "IrohView [Clip: Remote->Local]"
        );
        assert_eq!(
            Canvas::format_title("IrohView", ClipboardDirection::TwoWay, false, false, true),
            "IrohView [Clip: TWO-WAY!] [GRABBED]"
        );
        assert_eq!(
            Canvas::format_title("IrohView", ClipboardDirection::TwoWay, true, false, true),
            "IrohView [Clip: TWO-WAY!] [Mic: LIVE!] [GRABBED]"
        );
        assert_eq!(
            Canvas::format_title("IrohView", ClipboardDirection::TwoWay, true, true, true),
            "IrohView [Clip: TWO-WAY!] [Mic: LIVE!] [Cam: LIVE!] [GRABBED]"
        );
        assert_eq!(
            Canvas::format_title("IrohView", ClipboardDirection::Disabled, false, true, false),
            "IrohView [Clip: Off] [Cam: LIVE!]"
        );
        assert_eq!(
            Canvas::format_title("IrohView", ClipboardDirection::Disabled, true, false, false),
            "IrohView [Clip: Off] [Mic: LIVE!]"
        );
    }

    #[test]
    fn session_duration_measures_full_window_after_slow_cold_encoder_startup() {
        let t0 = Instant::now();
        let mut dur = SessionDuration::new(t0, Some(Duration::from_secs(2)));

        // Still negotiating before Sources arrives: must NOT expire at +2s.
        assert!(!dur.is_expired(true, false, &StreamStatus::Active, t0 + Duration::from_secs(2)));

        // Sources arrive, host is still probing hardware encoder (e.g. cold GPU wake taking 4s).
        dur.on_sources_received();
        assert!(!dur.is_expired(false, false, &StreamStatus::Active, t0 + Duration::from_secs(3)));
        assert!(!dur.is_expired(false, false, &StreamStatus::Active, t0 + Duration::from_secs(4)));

        // First decoded frame arrives at +4.5s -> full 2s window runs until +6.5s.
        let t_first = t0 + Duration::from_millis(4500);
        dur.on_first_frame(t_first);
        assert_eq!(dur.first_frame_at(), Some(t_first));
        assert!(!dur.is_expired(false, false, &StreamStatus::Active, t_first + Duration::from_millis(1999)));
        assert_eq!(
            dur.remaining(false, false, &StreamStatus::Active, t_first + Duration::from_millis(1500)),
            Some(Duration::from_millis(500))
        );
        assert!(dur.is_expired(false, false, &StreamStatus::Active, t_first + Duration::from_secs(2)));
        assert!(
            (dur.elapsed_seconds(t_first + Duration::from_secs(2)) - 2.0).abs() < 1e-6,
            "measured seconds should reflect active stream window"
        );
    }

    #[test]
    fn session_duration_never_hangs_on_empty_asleep_or_wedged_sessions() {
        let t0 = Instant::now();

        // 1. Explicitly empty sources after Sources received -> falls back to start + limit.
        let mut empty_dur = SessionDuration::new(t0, Some(Duration::from_secs(2)));
        empty_dur.on_sources_received();
        assert!(!empty_dur.is_expired(true, false, &StreamStatus::Active, t0 + Duration::from_millis(1999)));
        assert!(empty_dur.is_expired(true, false, &StreamStatus::Active, t0 + Duration::from_secs(2)));

        // 2. Display asleep -> falls back to start + limit.
        assert!(empty_dur.is_expired(false, false, &StreamStatus::DisplayAsleep, t0 + Duration::from_secs(2)));

        // 3. Locked screen with active lock-screen source still expects video frames during startup.
        let locked = StreamStatus::ScreenLocked {
            locker: "i3lock".into(),
        };
        assert!(!empty_dur.is_expired(false, false, &locked, t0 + Duration::from_secs(3)));

        // 4. Completely wedged host that never delivers frame #1 -> bounded by limit + startup_grace.
        let mut wedged = SessionDuration::new(t0, Some(Duration::from_secs(2)));
        wedged.on_sources_received();
        assert!(
            !wedged.is_expired(
                false,
                false,
                &StreamStatus::Active,
                t0 + Duration::from_secs(2) + DURATION_STARTUP_GRACE - Duration::from_millis(1)
            )
        );
        assert!(
            wedged.is_expired(
                false,
                false,
                &StreamStatus::Active,
                t0 + Duration::from_secs(2) + DURATION_STARTUP_GRACE
            )
        );
    }
}
