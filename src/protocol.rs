use anyhow::{Result, ensure};
use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeSet, HashMap},
    num::NonZeroU64,
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const ALPN: &[u8] = b"iroh-view/1";
pub const APP_VERSION: &str = env!("IROH_VIEW_VERSION");
pub const MAX_MESSAGE: usize = 1024 * 1024;
/// Maximum plain UTF-8 clipboard payload synced in either direction (256 KiB).
/// Chosen well below `MAX_MESSAGE` so JSON escaping never overflows control framing.
pub const MAX_CLIPBOARD_BYTES: usize = 256 * 1024;
pub const MAX_FRAME: usize = 8 * 1024 * 1024;
pub const MAX_SOURCES: usize = 16;
pub const HEADER: usize = 32;

/// Typed media track carried in `IV01`/`IV02` datagram headers.
/// On the wire, `Audio` encodes as `0` and `Video(NonZeroU64)` encodes as its non-zero video
/// source ID, preserving full wire compatibility while making audio/video ID collisions
/// unrepresentable in Rust code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaChannel {
    Audio,
    Video(NonZeroU64),
}

/// Reserved non-zero uplink channel ID for opt-in viewer webcam video frames.
/// In the viewer -> host direction, `0` (`MediaChannel::Audio`) carries viewer microphone Opus
/// packets and `1` (`MediaChannel::webcam()`) carries viewer webcam H.264 frames.
pub const WEBCAM_CHANNEL_ID: NonZeroU64 = NonZeroU64::MIN;

impl MediaChannel {
    pub const fn webcam() -> Self {
        Self::Video(WEBCAM_CHANNEL_ID)
    }

    pub const fn is_webcam(self) -> bool {
        matches!(self, Self::Video(id) if id.get() == WEBCAM_CHANNEL_ID.get())
    }

    pub fn video(id: u64) -> Result<Self> {
        let nz = NonZeroU64::new(id)
            .ok_or_else(|| anyhow::anyhow!("video source ID must be non-zero (0 is reserved on the wire for audio)"))?;
        Ok(Self::Video(nz))
    }

    pub const fn from_wire(raw: u64) -> Self {
        match NonZeroU64::new(raw) {
            Some(id) => Self::Video(id),
            None => Self::Audio,
        }
    }

    pub const fn to_wire(self) -> u64 {
        match self {
            Self::Audio => 0,
            Self::Video(id) => id.get(),
        }
    }

    pub const fn video_id(self) -> Option<NonZeroU64> {
        match self {
            Self::Audio => None,
            Self::Video(id) => Some(id),
        }
    }

    pub const fn is_audio(self) -> bool {
        matches!(self, Self::Audio)
    }
}

/// Open-set capability names negotiated between host and viewer on a rolling protocol.
pub mod cap {
    pub const MONITORS: &str = "monitors";
    pub const APPS: &str = "apps";
    pub const STATUS: &str = "status";
    pub const CURSOR: &str = "cursor";
    pub const LIVE_SELECTION: &str = "live_selection";
    pub const HOST_ACTIONS: &str = "host_actions";
    pub const FEC: &str = "fec";
    pub const ADAPTIVE_BITRATE: &str = "adaptive_bitrate";
    pub const AUTO_QUALITY: &str = "auto_quality";
    pub const QP: &str = "qp";
    pub const HEVC: &str = "hevc";
    pub const AV1: &str = "av1";
    pub const BIT10: &str = "10bit";
    pub const HDR: &str = "hdr";
    pub const YUV444: &str = "yuv444";
    pub const INTRA_REFRESH: &str = "intra_refresh";
    pub const MIRROR_GUARD: &str = "mirror_guard";
    pub const TOUCH: &str = "touch";
    pub const CLIPBOARD: &str = "clipboard";
    pub const MIC: &str = "mic";
    pub const WEBCAM: &str = "webcam";
    pub const PAUSE_VIDEO: &str = "pause_video";
    pub const AUTO_FPS: &str = "auto_fps";
    pub const AUTO_BITRATE: &str = "auto_bitrate";
    pub const GAMEPAD: &str = "gamepad";
}

/// Capabilities advertised by this build of `iroh-view`.
pub const LOCAL_CAPABILITIES: &[&str] = &[
    cap::MONITORS,
    cap::APPS,
    cap::STATUS,
    cap::CURSOR,
    cap::LIVE_SELECTION,
    cap::HOST_ACTIONS,
    cap::FEC,
    cap::ADAPTIVE_BITRATE,
    cap::AUTO_QUALITY,
    cap::QP,
    cap::HEVC,
    cap::AV1,
    cap::BIT10,
    cap::HDR,
    cap::YUV444,
    cap::INTRA_REFRESH,
    cap::MIRROR_GUARD,
    cap::TOUCH,
    cap::CLIPBOARD,
    cap::MIC,
    cap::WEBCAM,
    cap::PAUSE_VIDEO,
    cap::AUTO_FPS,
    cap::AUTO_BITRATE,
    cap::GAMEPAD,
];

pub fn local_capabilities() -> Vec<String> {
    LOCAL_CAPABILITIES.iter().map(|s| (*s).to_owned()).collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NegotiatedCapabilities {
    pub negotiated: BTreeSet<String>,
    pub local_only: BTreeSet<String>,
    pub peer_only: BTreeSet<String>,
}

impl NegotiatedCapabilities {
    pub fn negotiate(local: &[&str], peer: &[String]) -> Self {
        let local_set: BTreeSet<String> = local.iter().map(|s| (*s).to_owned()).collect();
        let peer_set: BTreeSet<String> = peer.iter().cloned().collect();
        let negotiated = local_set.intersection(&peer_set).cloned().collect();
        let local_only = local_set.difference(&peer_set).cloned().collect();
        let peer_only = peer_set.difference(&local_set).cloned().collect();
        Self {
            negotiated,
            local_only,
            peer_only,
        }
    }

    pub fn for_peer(peer: &[String]) -> Self {
        Self::negotiate(LOCAL_CAPABILITIES, peer)
    }

    pub fn has(&self, capability: &str) -> bool {
        self.negotiated.contains(capability)
    }

    pub fn list(&self) -> Vec<String> {
        self.negotiated.iter().cloned().collect()
    }

    /// Best-effort downgrade of optional stream settings that were not mutually negotiated.
    pub fn clamp_request(&self, req: &mut StreamRequest) -> Vec<String> {
        let mut warnings = Vec::new();
        if req.fec > 0 && !self.has(cap::FEC) {
            warnings.push(format!(
                "capability '{}' not negotiated; disabling FEC (requested {}%)",
                cap::FEC,
                req.fec
            ));
            req.fec = 0;
        }
        if req.adaptive_bitrate && !self.has(cap::ADAPTIVE_BITRATE) {
            warnings.push(format!(
                "capability '{}' not negotiated; disabling adaptive bitrate",
                cap::ADAPTIVE_BITRATE
            ));
            req.adaptive_bitrate = false;
        }
        if req.quality == "auto" && !self.has(cap::AUTO_QUALITY) {
            warnings.push(format!(
                "capability '{}' not negotiated; falling back to 'balanced' quality",
                cap::AUTO_QUALITY
            ));
            req.quality = "balanced".into();
        }
        if req.qp.is_some() && !self.has(cap::QP) {
            warnings.push(format!(
                "capability '{}' not negotiated; falling back to bitrate mode",
                cap::QP
            ));
            req.qp = None;
        }
        if req.hdr && !self.has(cap::HDR) {
            warnings.push(format!(
                "capability '{}' not negotiated; disabling HDR",
                cap::HDR
            ));
            req.hdr = false;
        }
        if req.bit10 && !self.has(cap::BIT10) {
            warnings.push(format!(
                "capability '{}' not negotiated; disabling 10-bit mode",
                cap::BIT10
            ));
            req.bit10 = false;
            req.hdr = false;
        }
        if req.yuv444 && !self.has(cap::YUV444) {
            warnings.push(format!(
                "capability '{}' not negotiated; disabling YUV 4:4:4",
                cap::YUV444
            ));
            req.yuv444 = false;
        }
        if req.intra_refresh && !self.has(cap::INTRA_REFRESH) {
            warnings.push(format!(
                "capability '{}' not negotiated; disabling intra-refresh",
                cap::INTRA_REFRESH
            ));
            req.intra_refresh = false;
        }
        if req.mirror_guard && !self.has(cap::MIRROR_GUARD) {
            req.mirror_guard = false;
        }
        if req.clipboard && !self.has(cap::CLIPBOARD) {
            req.clipboard = false;
        }
        if req.gamepad && !self.has(cap::GAMEPAD) {
            req.gamepad = false;
        }
        let is_hevc = req.encoder == "hevc" || req.encoder.starts_with("hevc_");
        let is_av1 = req.encoder == "av1" || req.encoder.starts_with("av1_");
        if is_hevc && !self.has(cap::HEVC) {
            warnings.push(format!(
                "capability '{}' not negotiated; falling back from '{}' to 'auto' encoder",
                cap::HEVC,
                req.encoder
            ));
            req.encoder = "auto".into();
        } else if is_av1 && !self.has(cap::AV1) {
            warnings.push(format!(
                "capability '{}' not negotiated; falling back from '{}' to 'auto' encoder",
                cap::AV1,
                req.encoder
            ));
            req.encoder = "auto".into();
        }
        warnings
    }
}

/// Log exchanged app versions and negotiated capabilities, emitting a warning when versions differ.
pub fn log_version_exchange(
    local_role: &str,
    peer_role: &str,
    prefix: Option<&str>,
    peer_version: Option<&str>,
    caps: &NegotiatedCapabilities,
) {
    let peer_display = peer_version.unwrap_or("unknown");
    let pfx = prefix.map(|p| format!("{p}: ")).unwrap_or_default();
    eprintln!(
        "{pfx}Version exchange: {local_role}={APP_VERSION}, {peer_role}={peer_display} ({} capabilities negotiated)",
        caps.negotiated.len()
    );
    if peer_version != Some(APP_VERSION) {
        eprintln!(
            "WARNING: {pfx}version mismatch ({local_role}={APP_VERSION}, {peer_role}={peer_display}); continuing best-effort with negotiated capabilities"
        );
        if !caps.local_only.is_empty() || !caps.peer_only.is_empty() {
            let mut parts = Vec::new();
            if !caps.local_only.is_empty() {
                let items: Vec<&str> = caps.local_only.iter().map(String::as_str).collect();
                parts.push(format!("{local_role}-only=[{}]", items.join(", ")));
            }
            if !caps.peer_only.is_empty() {
                let items: Vec<&str> = caps.peer_only.iter().map(String::as_str).collect();
                parts.push(format!("{peer_role}-only=[{}]", items.join(", ")));
            }
            eprintln!("WARNING: {pfx}capability differences: {}", parts.join("; "));
        }
    }
}

pub const DEFAULT_FPS: u32 = 60;
pub const MAX_FPS: u32 = 240;

/// Negotiate effective capture/encode FPS from the viewer's requested FPS, whether auto-FPS is
/// active, and the active host source's probed display refresh rate (if known).
///
/// - Explicit `--fps` (`auto_fps == false`): always honors `requested_fps` verbatim.
/// - Auto FPS (`auto_fps == true`): uses `min(viewer_hz, host_hz)` when the host display refresh
///   rate is known, or `viewer_hz` when the host display is headless/virtual/unknown.
pub fn negotiate_fps(requested_fps: u32, auto_fps: bool, host_refresh_hz: Option<u32>) -> u32 {
    let req = requested_fps.clamp(1, MAX_FPS);
    if !auto_fps {
        return req;
    }
    match host_refresh_hz.filter(|&hz| (1..=MAX_FPS).contains(&hz)) {
        Some(host_hz) => req.min(host_hz),
        None => req,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Source {
    pub id: u64,
    pub title: String,
    pub app: String,
    pub kind: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub parent: Option<u64>,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub refresh_hz: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Selection {
    Window(u64),
    App(String),
    Screen(String),
    Layout,
}

fn default_mirror_guard() -> bool {
    true
}

fn default_clipboard() -> bool {
    true
}

/// Plain UTF-8 clipboard text with redacted `Debug` output so clipboard contents can never be
/// leaked into logs via `{:?}` formatting.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClipboardText(String);

impl ClipboardText {
    pub fn new(text: String) -> Result<Self> {
        ensure!(
            text.len() <= MAX_CLIPBOARD_BYTES,
            "clipboard text exceeds {MAX_CLIPBOARD_BYTES} byte limit"
        );
        Ok(Self(text))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for ClipboardText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ClipboardText(<{} bytes>)", self.0.len())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamRequest {
    #[serde(default)]
    pub profile: bool,
    pub selection: Selection,
    pub fps: u32,
    #[serde(default)]
    pub auto_fps: bool,
    pub bitrate: u32,
    #[serde(default)]
    pub auto_bitrate: bool,
    #[serde(default)]
    pub adaptive_bitrate: bool,
    #[serde(default)]
    pub fec: u8,
    #[serde(default)]
    pub qp: Option<u8>,
    pub encoder: String,
    pub audio: bool,
    pub input: bool,
    #[serde(default)]
    pub local_isolated_input: bool,
    #[serde(default)]
    pub bit10: bool,
    #[serde(default)]
    pub hdr: bool,
    #[serde(default)]
    pub yuv444: bool,
    #[serde(default)]
    pub intra_refresh: bool,
    #[serde(default)]
    pub capture: String,
    #[serde(default)]
    pub quality: String,
    #[serde(default = "default_mirror_guard")]
    pub mirror_guard: bool,
    #[serde(default = "default_clipboard")]
    pub clipboard: bool,
    #[serde(default)]
    pub gamepad: bool,
}

impl StreamRequest {
    const KNOWN_CAPTURES: &'static [&'static str] =
        &["", "auto", "x11", "kms", "pipewire", "dxgi", "wgc", "gdi"];
    const KNOWN_QUALITIES: &'static [&'static str] = &["", "auto", "fast", "balanced", "high"];
    const KNOWN_ENCODERS: &'static [&'static str] = &[
        "auto",
        "hevc",
        "av1",
        "h264_nvenc",
        "hevc_nvenc",
        "av1_nvenc",
        "h264_vaapi",
        "hevc_vaapi",
        "av1_vaapi",
        "h264_qsv",
        "hevc_qsv",
        "av1_qsv",
        "h264_amf",
        "hevc_amf",
        "av1_amf",
        "h264_mf",
        "hevc_mf",
        "libx264",
    ];

    pub fn validate(&self) -> Result<()> {
        ensure!((1..=240).contains(&self.fps), "fps must be 1..240");
        ensure!(
            (100..=200_000).contains(&self.bitrate),
            "bitrate must be 100..200000 kbit/s"
        );
        ensure!(
            self.qp.is_none_or(|qp| qp <= 51),
            "H264 quantizer must be 0..51"
        );
        ensure!(
            !self.adaptive_bitrate || self.qp.is_none(),
            "adaptive bitrate requires bitrate mode"
        );
        ensure!(self.fec <= 50, "FEC must be 0..50 percent");
        ensure!(
            !(self.yuv444 && (self.bit10 || self.hdr)),
            "10-bit/HDR cannot be combined with YUV 4:4:4 yet"
        );
        ensure!(
            Self::KNOWN_CAPTURES.contains(&self.capture.as_str()),
            "unsupported capture backend"
        );
        ensure!(
            Self::KNOWN_QUALITIES.contains(&self.quality.as_str()),
            "unsupported quality preset"
        );
        ensure!(
            Self::KNOWN_ENCODERS.contains(&self.encoder.as_str()),
            "unsupported encoder"
        );
        Ok(())
    }

    /// Host-side validation that enforces safety bounds while gracefully downgrading unknown
    /// future option values and unnegotiated capabilities instead of rejecting mismatched clients.
    pub fn sanitize_for_host(&mut self, caps: &NegotiatedCapabilities) -> Result<Vec<String>> {
        ensure!((1..=240).contains(&self.fps), "fps must be 1..240");
        ensure!(
            (100..=200_000).contains(&self.bitrate),
            "bitrate must be 100..200000 kbit/s"
        );
        ensure!(
            self.qp.is_none_or(|qp| qp <= 51),
            "H264 quantizer must be 0..51"
        );
        ensure!(self.fec <= 50, "FEC must be 0..50 percent");

        let mut warnings = Vec::new();
        if self.adaptive_bitrate && self.qp.is_some() {
            warnings.push("adaptive bitrate conflicts with QP; disabling adaptive bitrate".into());
            self.adaptive_bitrate = false;
        }
        if self.yuv444 && (self.bit10 || self.hdr) {
            warnings.push("10-bit/HDR cannot be combined with YUV 4:4:4; disabling YUV 4:4:4".into());
            self.yuv444 = false;
        }
        if !Self::KNOWN_CAPTURES.contains(&self.capture.as_str()) {
            warnings.push(format!(
                "unsupported capture backend '{}'; falling back to 'auto'",
                self.capture
            ));
            self.capture = "auto".into();
        }
        if !Self::KNOWN_QUALITIES.contains(&self.quality.as_str()) {
            warnings.push(format!(
                "unsupported quality preset '{}'; falling back to 'balanced'",
                self.quality
            ));
            self.quality = "balanced".into();
        }
        if !Self::KNOWN_ENCODERS.contains(&self.encoder.as_str()) {
            warnings.push(format!(
                "unsupported encoder '{}'; falling back to 'auto'",
                self.encoder
            ));
            self.encoder = "auto".into();
        }
        warnings.extend(caps.clamp_request(self));
        Ok(warnings)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapRequest {
    pub client: iroh::EndpointId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

impl BootstrapRequest {
    pub fn new(client: iroh::EndpointId) -> Self {
        Self {
            client,
            app_version: Some(APP_VERSION.to_owned()),
            capabilities: local_capabilities(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapReply {
    pub addr: iroh::EndpointAddr,
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

impl BootstrapReply {
    pub fn new(addr: iroh::EndpointAddr, session: String) -> Self {
        Self {
            addr,
            session,
            app_version: Some(APP_VERSION.to_owned()),
            capabilities: local_capabilities(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum HostAction {
    /// Wake host display(s) from DPMS power-saving / screensaver blanking.
    WakeDisplay,
    /// Unminimize / restore (and optionally maximize) the subscribed window on the host.
    RestoreWindow { id: u64, maximize: bool },
    /// Unminimize / restore (and optionally maximize) hidden windows belonging to the subscribed app.
    RestoreApp { app: String, maximize: bool },
    /// Immediately re-probe host windows/monitors and force a fresh keyframe on active tracks.
    RefreshSources,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ClientMessage {
    List,
    Subscribe(StreamRequest),
    SetSelection(Selection),
    Keyframe(u64),
    Input(Input),
    Action(HostAction),
    Clipboard { text: ClipboardText },
    /// Enable or disable opt-in viewer microphone -> host virtual microphone forwarding.
    SetMic { enabled: bool },
    /// Enable or disable opt-in viewer webcam -> host virtual webcam forwarding.
    SetWebcam {
        enabled: bool,
        #[serde(default)]
        width: u32,
        #[serde(default)]
        height: u32,
        #[serde(default)]
        fps: u32,
    },
    /// Pause or resume host video capture/encoding while all viewer windows are hidden/minimized.
    SetVideoPaused { paused: bool },
    Stop,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Motion,
    Up,
    Cancel,
    Frame,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Input {
    Motion {
        source: u64,
        x: i32,
        y: i32,
    },
    Button {
        source: u64,
        button: u32,
        down: bool,
    },
    Key {
        source: u64,
        keysym: u64,
        down: bool,
    },
    Touch {
        source: u64,
        id: i32,
        phase: TouchPhase,
        x: i32,
        y: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        major: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minor: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orientation: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pressure: Option<u16>,
    },
    GamepadConnect {
        slot: u8,
        name: String,
    },
    GamepadState {
        slot: u8,
        buttons: u16,
        lx: i16,
        ly: i16,
        rx: i16,
        ry: i16,
        lt: u8,
        rt: u8,
    },
    GamepadDisconnect {
        slot: u8,
    },
    ReleaseAll,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum StreamStatus {
    /// Normal active video streaming.
    Active,
    /// Selected `--window` exists in X11, but is currently minimized, hidden, or on another workspace.
    WindowMinimized { id: u64, title: String },
    /// Selected `--window` was closed or destroyed.
    WindowClosed { id: u64 },
    /// Selected `--app` has matching windows, but all are currently minimized or hidden.
    AppMinimized { app: String },
    /// Selected `--app` currently has no open windows.
    WaitingForApp { app: String },
    /// Selected `--screen` monitor is disconnected or disabled.
    ScreenUnavailable { name: String },
    /// Captured desktop/monitor is covered by an X11 screen locker.
    ScreenLocked { locker: String },
    /// Host display is powered off or asleep via X11 DPMS.
    DisplayAsleep,
    /// Host capture failed transiently and is retrying.
    CaptureRetrying { detail: String },
    /// KMS scanout is paused by the hall-of-mirrors guard while a viewer overlaps the display.
    MirrorGuardPaused,
}

impl StreamStatus {
    /// Concise human-readable description suitable for viewer and host stderr logs.
    pub fn log_summary(&self) -> String {
        match self {
            Self::Active => "active".into(),
            Self::WindowMinimized { id, title } => {
                if title.is_empty() {
                    format!("window minimized or hidden (0x{id:x})")
                } else {
                    format!("window minimized or hidden: {title} (0x{id:x})")
                }
            }
            Self::WindowClosed { id } => format!("window closed (0x{id:x})"),
            Self::AppMinimized { app } => format!("application minimized or hidden: {app}"),
            Self::WaitingForApp { app } => format!("waiting for application: {app}"),
            Self::ScreenUnavailable { name } => format!("display unavailable: {name}"),
            Self::ScreenLocked { locker } => {
                if locker.is_empty() {
                    "screen locked".into()
                } else {
                    format!("screen locked ({locker})")
                }
            }
            Self::DisplayAsleep => "display asleep (DPMS)".into(),
            Self::CaptureRetrying { detail } => {
                if detail.is_empty() {
                    "capture paused (retrying)".into()
                } else {
                    format!("capture paused (retrying): {detail}")
                }
            }
            Self::MirrorGuardPaused => {
                "mirror guard paused capture (viewer overlaps remote display)".into()
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServerMessage {
    Performance(Vec<crate::metrics::HostTiming>),
    Sources(Vec<Source>),
    Monitors(Vec<Source>),
    Apps(Vec<String>),
    Status(StreamStatus),
    Encoder {
        source: u64,
        name: String,
        capture: String,
        #[serde(default)]
        qp: Option<u8>,
        #[serde(default)]
        adaptive_bitrate: bool,
        #[serde(default)]
        fec: u8,
    },
    CursorShape {
        width: u16,
        height: u16,
        xhot: u16,
        yhot: u16,
        rgba: Vec<u8>,
    },
    CursorPos {
        x: i32,
        y: i32,
        visible: bool,
    },
    Clipboard {
        text: ClipboardText,
    },
    /// Host acknowledgement/status for opt-in viewer microphone -> host virtual microphone.
    MicStatus {
        active: bool,
        detail: String,
    },
    /// Host acknowledgement/status for opt-in viewer webcam -> host virtual webcam.
    WebcamStatus {
        active: bool,
        detail: String,
    },
    /// Request an immediate IDR keyframe from the viewer's webcam encoder (e.g. after packet loss).
    WebcamKeyframe,
    /// Dual-motor rumble feedback from a host virtual gamepad back to the viewer controller.
    GamepadRumble {
        slot: u8,
        strong: u16,
        weak: u16,
    },
    Error(String),
}

/// Match `(app, title)` window pairs against a `--app` query with case-insensitive exact match
/// first, then unambiguous desktop-ID/token, substring, or title-segment fallback.
pub fn match_app_indices(items: &[(&str, &str)], query: &str) -> Vec<usize> {
    let q = query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let q_lower = q.to_ascii_lowercase();
    let is_unambiguous = |indices: &[usize]| -> bool {
        if indices.is_empty() {
            return false;
        }
        let mut distinct: Vec<String> = Vec::new();
        for &i in indices {
            let key = items[i].0.trim().to_ascii_lowercase();
            let key = if key.is_empty() {
                format!("__idx_{i}")
            } else {
                key
            };
            if !distinct.contains(&key) {
                distinct.push(key);
                if distinct.len() > 1 {
                    return false;
                }
            }
        }
        true
    };

    // Tier 1: exact case-insensitive match on app name/class.
    let exact: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, (app, _))| !app.is_empty() && app.eq_ignore_ascii_case(q))
        .map(|(i, _)| i)
        .collect();
    if !exact.is_empty() {
        return exact;
    }

    // Tier 2: reverse-DNS desktop ID or token match on app name (e.g. org.kde.konsole, chromium-browser).
    let token: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, (app, _))| {
            let trimmed = app
                .trim()
                .strip_suffix(".desktop")
                .unwrap_or(app.trim());
            !trimmed.is_empty()
                && trimmed
                    .split(['.', '-', '_', ' '])
                    .any(|seg| !seg.is_empty() && seg.eq_ignore_ascii_case(q))
        })
        .map(|(i, _)| i)
        .collect();
    if is_unambiguous(&token) {
        return token;
    }

    // Tier 3: case-insensitive substring match on app name when unambiguous.
    let app_sub: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, (app, _))| app.to_ascii_lowercase().contains(&q_lower))
        .map(|(i, _)| i)
        .collect();
    if is_unambiguous(&app_sub) {
        return app_sub;
    }

    // Tier 4: case-insensitive window title segment or word match when unambiguous
    // (e.g. custom-profile Chromium window titled "... - Chromium" with app_id "quest-claude-voice").
    let title_match: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, (_, title))| {
            title.split(" - ").any(|seg| seg.trim().eq_ignore_ascii_case(q))
                || title
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|word| !word.is_empty() && word.eq_ignore_ascii_case(q))
        })
        .map(|(i, _)| i)
        .collect();
    if is_unambiguous(&title_match) {
        return title_match;
    }

    Vec::new()
}

/// Well-known X11 / Wayland screen locker identifiers.
pub const KNOWN_SCREEN_LOCKERS: &[&str] = &[
    "i3lock",
    "slock",
    "xsecurelock",
    "xscreensaver",
    "light-locker",
    "physlock",
    "alock",
    "xtrlock",
    "betterlockscreen",
    "gnome-screensaver",
    "mate-screensaver",
    "xfce4-screensaver",
    "cinnamon-screensaver",
    "kscreenlocker",
    "swaylock",
    "hyprlock",
    "winlogon",
    "logonui",
];

fn matches_locker_token(token: &str, locker: &str) -> bool {
    token == locker
        || token
            .strip_prefix(locker)
            .is_some_and(|rest| rest.starts_with('_') || rest.starts_with('-'))
}

/// Identify whether a window's `WM_CLASS` (NUL-separated), title, or process `comm` matches a
/// known screen locker.
pub fn match_screen_locker(class: &str, title: &str, comm: Option<&str>) -> Option<&'static str> {
    let class_lower = class.to_ascii_lowercase();
    let title_lower = title.to_ascii_lowercase();
    let comm_lower = comm.map(|c| c.trim().to_ascii_lowercase());
    for &locker in KNOWN_SCREEN_LOCKERS {
        if class_lower
            .split('\0')
            .filter(|p| !p.is_empty())
            .any(|p| matches_locker_token(p, locker))
        {
            return Some(locker);
        }
        if let Some(ref c) = comm_lower
            && matches_locker_token(c, locker)
        {
            return Some(locker);
        }
        if !title_lower.is_empty()
            && title_lower
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
                .filter(|t| !t.is_empty())
                .any(|t| matches_locker_token(t, locker))
        {
            return Some(locker);
        }
    }
    None
}

/// Return true if `(x, y, w, h)` has a non-empty intersection with at least one visible rectangle
/// in `bounds` (using `i64` arithmetic to avoid overflow on extreme parked coordinates).
/// If `bounds` is empty, returns `true`.
pub fn rect_intersects_any(x: i32, y: i32, w: u32, h: u32, bounds: &[(i32, i32, u32, u32)]) -> bool {
    if w == 0 || h == 0 {
        return false;
    }
    if bounds.is_empty() {
        return true;
    }
    let x0 = i64::from(x);
    let y0 = i64::from(y);
    let x1 = x0 + i64::from(w);
    let y1 = y0 + i64::from(h);
    bounds.iter().any(|&(bx, by, bw, bh)| {
        if bw == 0 || bh == 0 {
            return false;
        }
        let bx0 = i64::from(bx);
        let by0 = i64::from(by);
        let bx1 = bx0 + i64::from(bw);
        let by1 = by0 + i64::from(bh);
        x0 < bx1 && x1 > bx0 && y0 < by1 && y1 > by0
    })
}

/// Compute a centered, size-clamped on-screen rectangle inside `target` `(tx, ty, tw, th)` for
/// restoring an off-screen window.
pub fn place_window_inside_bounds(
    ww: u32,
    wh: u32,
    target: (i32, i32, u32, u32),
) -> (i32, i32, u32, u32) {
    let (tx, ty, tw, th) = target;
    let tw = tw.max(2);
    let th = th.max(2);
    let new_w = ww.clamp(2, tw);
    let new_h = wh.clamp(2, th);
    let new_x = tx.saturating_add(((tw - new_w) / 2) as i32);
    let new_y = ty.saturating_add(((th - new_h) / 2) as i32);
    (new_x, new_y, new_w, new_h)
}

/// Pick the best display source (`screen` or `layout`) to stream temporarily while the host screen
/// is locked during `--app`, `--window`, or disconnected `--screen` sessions.
pub fn pick_lock_screen_source(all_sources: &[Source], hint_sources: &[Source]) -> Option<Source> {
    let screens: Vec<&Source> = all_sources.iter().filter(|s| s.kind == "screen").collect();
    if let Some(hint) = hint_sources.first()
        && !screens.is_empty()
    {
        let cx = i64::from(hint.x) + i64::from(hint.width) / 2;
        let cy = i64::from(hint.y) + i64::from(hint.height) / 2;
        if let Some(containing) = screens.iter().find(|m| {
            cx >= i64::from(m.x)
                && cy >= i64::from(m.y)
                && cx < i64::from(m.x) + i64::from(m.width)
                && cy < i64::from(m.y) + i64::from(m.height)
        }) {
            return Some((*containing).clone());
        }
        // If center is off-screen (e.g. partially off-screen window), pick screen with largest overlap.
        let hx0 = i64::from(hint.x);
        let hy0 = i64::from(hint.y);
        let hx1 = hx0 + i64::from(hint.width);
        let hy1 = hy0 + i64::from(hint.height);
        if let Some(best) = screens
            .iter()
            .filter_map(|m| {
                let ox0 = hx0.max(i64::from(m.x));
                let oy0 = hy0.max(i64::from(m.y));
                let ox1 = hx1.min(i64::from(m.x) + i64::from(m.width));
                let oy1 = hy1.min(i64::from(m.y) + i64::from(m.height));
                (ox1 > ox0 && oy1 > oy0).then_some(((ox1 - ox0) as u64 * (oy1 - oy0) as u64, *m))
            })
            .max_by_key(|(area, _)| *area)
            .map(|(_, m)| m)
        {
            return Some(best.clone());
        }
    }
    if let Some(primary) = screens.iter().find(|m| m.primary) {
        return Some((*primary).clone());
    }
    if let Some(first) = screens.first() {
        return Some((*first).clone());
    }
    all_sources.iter().find(|s| s.kind == "layout").cloned()
}

/// Pure, unified host selection and stream status resolver combining logical selection
/// (`App`, `Window`, `Screen`, `Layout`), screen-lock state, and DPMS sleep state.
///
/// Security & UX invariant:
/// - While `locker` is `Some(_)`, `--app` and `--window` (and disconnected `--screen`) NEVER leak
///   underlying application pixels; instead they temporarily substitute the display showing the
///   lock screen so the viewer can see and unlock the host, and automatically snap back to the
///   logical selection the moment the host unlocks.
pub fn resolve_effective_selection(
    selection: &Selection,
    all_sources: &[Source],
    selected: Vec<Source>,
    locker: Option<String>,
    display_asleep: bool,
    unlocked_empty_status: StreamStatus,
) -> (Vec<Source>, StreamStatus) {
    if let Some(locker_name) = locker {
        let effective_sources = if matches!(selection, Selection::Layout | Selection::Screen(_))
            && !selected.is_empty()
        {
            selected
        } else {
            pick_lock_screen_source(all_sources, &selected)
                .into_iter()
                .collect()
        };
        let status = if display_asleep {
            StreamStatus::DisplayAsleep
        } else {
            StreamStatus::ScreenLocked {
                locker: locker_name,
            }
        };
        return (effective_sources, status);
    }
    if display_asleep {
        if !selected.is_empty() {
            return (selected, StreamStatus::DisplayAsleep);
        }
        return (Vec::new(), unlocked_empty_status);
    }
    if !selected.is_empty() {
        (selected, StreamStatus::Active)
    } else {
        (Vec::new(), unlocked_empty_status)
    }
}

/// Extract sorted, case-insensitively deduplicated open application names from window sources.
pub fn extract_open_apps(sources: &[Source]) -> Vec<String> {
    let mut apps: Vec<String> = Vec::new();
    for s in sources {
        if s.kind != "window" {
            continue;
        }
        let app = s.app.trim();
        if app.is_empty()
            || app.eq_ignore_ascii_case("IrohView")
            || app.eq_ignore_ascii_case("iroh-view")
            || match_screen_locker(app, &s.title, None).is_some()
        {
            continue;
        }
        if !apps.iter().any(|existing| existing.eq_ignore_ascii_case(app)) {
            apps.push(app.to_owned());
        }
    }
    apps.sort_by_key(|a| a.to_ascii_lowercase());
    apps
}

pub async fn write_message<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    let data = serde_json::to_vec(msg)?;
    ensure!(data.len() <= MAX_MESSAGE, "message too large");
    w.write_u32(data.len() as u32).await?;
    w.write_all(&data).await?;
    w.flush().await?;
    Ok(())
}

pub async fn read_message<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> Result<T> {
    let len = r.read_u32().await? as usize;
    ensure!(len <= MAX_MESSAGE, "message too large");
    let mut data = vec![0; len];
    r.read_exact(&mut data).await?;
    Ok(serde_json::from_slice(&data)?)
}

/// Best-effort rolling message reader: skips unrecognized enum variants from newer/older peers
/// with a warning instead of terminating the control stream.
pub async fn read_message_best_effort<R: AsyncRead + Unpin, T: DeserializeOwned>(
    r: &mut R,
) -> Result<Option<T>> {
    let len = r.read_u32().await? as usize;
    ensure!(len <= MAX_MESSAGE, "message too large");
    let mut data = vec![0; len];
    r.read_exact(&mut data).await?;
    match serde_json::from_slice::<T>(&data) {
        Ok(msg) => Ok(Some(msg)),
        Err(err) if err.to_string().contains("unknown variant") => {
            eprintln!("WARNING: ignoring unrecognized control message: {err}");
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

#[derive(Debug, Clone)]
pub struct MediaFrame {
    pub channel: MediaChannel,
    pub sequence: u64,
    pub key: bool,
    pub data: Vec<u8>,
}

pub fn fragments(frame: &MediaFrame, mtu: usize) -> Result<Vec<Bytes>> {
    fragments_with_fec(frame, mtu, 0)
}

pub fn fragments_with_fec(frame: &MediaFrame, mtu: usize, fec: u8) -> Result<Vec<Bytes>> {
    ensure!(mtu > HEADER && mtu <= 65535, "invalid datagram MTU");
    ensure!(fec <= 50, "invalid FEC percentage");
    ensure!(
        !frame.data.is_empty() && frame.data.len() <= MAX_FRAME,
        "invalid frame size"
    );
    let chunk = if fec == 0 {
        mtu - HEADER
    } else {
        ensure!(mtu - HEADER >= 256, "MTU too small for FEC");
        ((mtu - HEADER) & !1).min(frame.data.len().next_multiple_of(2))
    };
    let count = frame.data.len().div_ceil(chunk);
    ensure!(count <= u16::MAX as usize, "too many fragments");
    let recovery_count = (count * fec as usize).div_ceil(100);
    ensure!(
        count + recovery_count <= u16::MAX as usize,
        "too many FEC fragments"
    );
    let mut padded = Vec::new();
    let data = if fec == 0 {
        frame.data.as_slice()
    } else {
        padded.extend_from_slice(&frame.data);
        padded.resize(count * chunk, 0);
        &padded
    };
    let recovery = if recovery_count == 0 {
        Vec::new()
    } else {
        reed_solomon_simd::encode(count, recovery_count, data.chunks(chunk))?
    };
    let magic = if fec == 0 { b"IV01" } else { b"IV02" };
    let total_packets = count + recovery.len();
    let total_bytes = total_packets * HEADER + data.len() + recovery.len() * chunk;
    let mut slab = BytesMut::with_capacity(total_bytes);
    let mut out = Vec::with_capacity(total_packets);
    for (i, payload) in data
        .chunks(chunk)
        .chain(recovery.iter().map(Vec::as_slice))
        .enumerate()
    {
        slab.put_slice(magic);
        slab.put_u64(frame.channel.to_wire());
        slab.put_u64(frame.sequence);
        slab.put_u32(frame.data.len() as u32);
        slab.put_u16(i as u16);
        slab.put_u16(count as u16);
        slab.put_u16(chunk as u16);
        slab.put_u8(u8::from(frame.key));
        slab.put_u8(fec);
        slab.put_slice(payload);
        out.push(slab.split().freeze());
    }
    Ok(out)
}

struct Pending {
    sequence: u64,
    key: bool,
    data: Vec<u8>,
    seen: Vec<bool>,
    received: usize,
    max_index: usize,
    in_order_steps: usize,
    loss_signaled: bool,
    chunk: usize,
    started: Instant,
    size: usize,
    fec: u8,
    recovery: Vec<Option<Bytes>>,
}

impl Pending {
    fn budget(&self) -> usize {
        self.data.len() + self.recovery.len() * self.chunk
    }
}

#[derive(Default)]
pub struct Reassembler {
    pending: HashMap<MediaChannel, Pending>,
    completed: HashMap<MediaChannel, u64>,
    unrecoverable_loss: Option<NonZeroU64>,
    data_pool: Vec<Vec<u8>>,
    seen_pool: Vec<Vec<bool>>,
    recovery_pool: Vec<Vec<Option<Bytes>>>,
    pub recovered_frames: u64,
    pub early_loss_signals: u64,
}

impl Reassembler {
    /// Return a spent `MediaFrame.data` buffer for reuse so steady-state video/audio reassembly
    /// avoids per-frame heap allocations, `mmap`/`munmap` churn, and page faults.
    pub fn recycle_buffer(&mut self, mut buf: Vec<u8>) {
        if self.data_pool.len() < 6 && buf.capacity() <= 2 * 1024 * 1024 {
            buf.clear();
            self.data_pool.push(buf);
        }
    }

    fn recycle_pending(&mut self, mut p: Pending) {
        self.recycle_buffer(p.data);
        if self.seen_pool.len() < 6 {
            p.seen.clear();
            self.seen_pool.push(p.seen);
        }
        if self.recovery_pool.len() < 6 {
            p.recovery.clear();
            self.recovery_pool.push(p.recovery);
        }
    }

    fn take_data_buf(&mut self, capacity: usize, need_zero_tail: bool) -> Vec<u8> {
        let mut buf = self.data_pool.pop().unwrap_or_default();
        if buf.capacity() < capacity {
            buf.reserve(capacity - buf.capacity());
        }
        if need_zero_tail {
            buf.clear();
            buf.resize(capacity, 0);
        } else {
            // For non-FEC frames (`fec == 0`), `seen` guarantees every byte in `0..size` is
            // written before the frame is returned, so we only zero-fill when growing `len`.
            buf.resize(capacity, 0);
        }
        buf
    }

    fn take_seen_buf(&mut self, len: usize) -> Vec<bool> {
        let mut buf = self.seen_pool.pop().unwrap_or_default();
        buf.clear();
        buf.resize(len, false);
        buf
    }

    fn take_recovery_buf(&mut self, len: usize) -> Vec<Option<Bytes>> {
        let mut buf = self.recovery_pool.pop().unwrap_or_default();
        buf.clear();
        buf.resize(len, None);
        buf
    }

    /// Retain active video tracks (always keeping the `Audio` channel).
    pub fn retain_video_sources(&mut self, sources: &[NonZeroU64]) {
        let keep = |ch: &MediaChannel| match ch {
            MediaChannel::Audio => true,
            MediaChannel::Video(id) => sources.contains(id),
        };
        self.pending.retain(|ch, _| keep(ch));
        self.completed.retain(|ch, _| keep(ch));
    }

    /// Returns a video source ID if the last `push()` detected unrecoverable packet loss early
    /// (either an abandoned incomplete prior frame or mid-frame loss exceeding FEC capacity).
    pub fn take_loss_signal(&mut self) -> Option<NonZeroU64> {
        self.unrecoverable_loss.take()
    }
    pub fn push(&mut self, data: &[u8]) -> Result<Option<MediaFrame>> {
        ensure!(
            data.len() >= HEADER && (&data[..4] == b"IV01" || &data[..4] == b"IV02"),
            "invalid media header"
        );
        let channel = MediaChannel::from_wire(u64::from_be_bytes(data[4..12].try_into()?));
        let sequence = u64::from_be_bytes(data[12..20].try_into()?);
        let size = u32::from_be_bytes(data[20..24].try_into()?) as usize;
        let index = u16::from_be_bytes(data[24..26].try_into()?) as usize;
        let count = u16::from_be_bytes(data[26..28].try_into()?) as usize;
        let chunk = u16::from_be_bytes(data[28..30].try_into()?) as usize;
        let key = data[30] != 0;
        let fec = if &data[..4] == b"IV02" { data[31] } else { 0 };
        ensure!(
            fec <= 50 && (&data[..4] != b"IV02" || fec > 0),
            "invalid FEC percentage"
        );
        ensure!(
            size > 0 && size <= MAX_FRAME && chunk > 0,
            "invalid frame bounds"
        );
        let recovery_count = (count * fec as usize).div_ceil(100);
        ensure!(
            fec == 0 || (chunk.is_multiple_of(2) && (chunk >= 256 || size <= chunk)),
            "invalid FEC shard size"
        );
        ensure!(
            count == size.div_ceil(chunk)
                && index < count + recovery_count
                && count + recovery_count <= u16::MAX as usize,
            "invalid fragment count"
        );
        let offset = index * chunk;
        let length = if fec == 0 {
            chunk.min(size - offset)
        } else {
            chunk
        };
        ensure!(data.len() == HEADER + length, "invalid fragment length");
        if self
            .completed
            .get(&channel)
            .is_some_and(|last| sequence <= *last)
        {
            return Ok(None);
        }
        let new_frame = match self.pending.get(&channel) {
            Some(p) if sequence < p.sequence => return Ok(None),
            Some(p) if sequence > p.sequence => {
                if let MediaChannel::Video(video_id) = channel
                    && !p.loss_signaled
                    && !key
                {
                    self.unrecoverable_loss = Some(video_id);
                    self.early_loss_signals += 1;
                }
                if let Some(abandoned) = self.pending.remove(&channel) {
                    self.recycle_pending(abandoned);
                }
                true
            }
            Some(_) => false,
            None => true,
        };
        if new_frame {
            // Expire abandoned frames only at frame boundaries instead of every datagram.
            let now = Instant::now();
            self.pending
                .retain(|_, p| now.saturating_duration_since(p.started) < Duration::from_millis(250));
            ensure!(
                self.pending.len() < MAX_SOURCES + 1,
                "too many media tracks"
            );
            let allocated: usize = self.pending.values().map(Pending::budget).sum();
            let capacity = if fec == 0 { size } else { count * chunk };
            ensure!(
                allocated + capacity + recovery_count * chunk <= 32 * 1024 * 1024,
                "reassembly budget exceeded"
            );
            let buf = self.take_data_buf(capacity, fec > 0);
            let seen = self.take_seen_buf(count + recovery_count);
            let recovery = self.take_recovery_buf(recovery_count);
            self.pending.insert(
                channel,
                Pending {
                    sequence,
                    key,
                    data: buf,
                    seen,
                    received: 0,
                    max_index: 0,
                    in_order_steps: 0,
                    loss_signaled: false,
                    chunk,
                    started: now,
                    size,
                    fec,
                    recovery,
                },
            );
        }
        let p = self.pending.get_mut(&channel).unwrap();
        ensure!(
            p.size == size
                && p.seen.len() == count + recovery_count
                && p.chunk == chunk
                && p.key == key
                && p.fec == fec,
            "inconsistent frame header"
        );
        if !p.seen[index] {
            if index < count {
                p.data[offset..offset + length].copy_from_slice(&data[HEADER..]);
            } else {
                p.recovery[index - count] = Some(Bytes::copy_from_slice(&data[HEADER..]));
            }
            p.seen[index] = true;
            if p.received > 0 && index > p.max_index {
                p.in_order_steps += 1;
            }
            p.max_index = p.max_index.max(index);
            p.received += 1;
        }
        if p.received != count {
            // Speculative mid-frame loss detection (Moonlight-style): if packets arrive mostly
            // in order and we have already skipped more shards than FEC parity + small reorder
            // slack, signal unrecoverable loss immediately instead of waiting for the next frame.
            const REORDER_SLACK: usize = 4;
            if let MediaChannel::Video(video_id) = channel
                && !p.loss_signaled
                && p.in_order_steps >= 4
            {
                let missing_below_max = (p.max_index + 1).saturating_sub(p.received);
                if missing_below_max > recovery_count + REORDER_SLACK {
                    p.loss_signaled = true;
                    self.unrecoverable_loss = Some(video_id);
                    self.early_loss_signals += 1;
                }
            }
            return Ok(None);
        }
        let mut p = self.pending.remove(&channel).unwrap();
        if p.seen[..count].iter().any(|seen| !seen) {
            let restored = reed_solomon_simd::decode(
                count,
                recovery_count,
                p.data.chunks(chunk).enumerate().filter(|(i, _)| p.seen[*i]),
                p.recovery
                    .iter()
                    .enumerate()
                    .filter_map(|(i, shard)| shard.as_ref().map(|data| (i, data))),
            )?;
            for (index, shard) in restored {
                p.data[index * chunk..(index + 1) * chunk].copy_from_slice(&shard);
            }
            self.recovered_frames += 1;
        }
        p.data.truncate(size);
        let completed_data = p.data;
        if self.seen_pool.len() < 6 {
            p.seen.clear();
            self.seen_pool.push(p.seen);
        }
        if self.recovery_pool.len() < 6 {
            p.recovery.clear();
            self.recovery_pool.push(p.recovery);
        }
        ensure!(
            self.completed.contains_key(&channel) || self.completed.len() < MAX_SOURCES + 1,
            "too many media tracks"
        );
        self.completed.insert(channel, sequence);
        Ok(Some(MediaFrame {
            channel,
            sequence,
            key,
            data: completed_data,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profiling_requires_client_opt_in() {
        let request: StreamRequest = serde_json::from_str(r#"{"selection":"Layout","fps":60,"bitrate":12000,"encoder":"auto","audio":false,"input":false}"#).unwrap();
        assert!(!request.profile);
        assert_eq!(request.qp, None);
        assert!(!request.adaptive_bitrate);
        assert_eq!(request.fec, 0);
        assert!(request.mirror_guard);
        assert!(!request.local_isolated_input);
        request.validate().unwrap();
    }
    #[test]
    fn media_channel_rejects_zero_video_id_and_roundtrips_wire() {
        assert!(MediaChannel::video(0).is_err());
        assert_eq!(MediaChannel::from_wire(0), MediaChannel::Audio);
        assert_eq!(MediaChannel::Audio.to_wire(), 0);
        let ch = MediaChannel::video(42).unwrap();
        assert_eq!(ch.to_wire(), 42);
        assert_eq!(MediaChannel::from_wire(42), ch);
        assert_eq!(ch.video_id().map(NonZeroU64::get), Some(42));
        assert!(MediaChannel::Audio.is_audio());
        assert!(!ch.is_audio());
        let cam = MediaChannel::webcam();
        assert!(cam.is_webcam());
        assert!(!cam.is_audio());
        assert_eq!(MediaChannel::from_wire(cam.to_wire()), cam);
        assert!(LOCAL_CAPABILITIES.contains(&cap::WEBCAM));
        let set_cam: ClientMessage = serde_json::from_str(
            &serde_json::to_string(&ClientMessage::SetWebcam {
                enabled: true,
                width: 1280,
                height: 720,
                fps: 30,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            set_cam,
            ClientMessage::SetWebcam {
                enabled: true,
                width: 1280,
                height: 720,
                fps: 30
            }
        ));
    }

    #[test]
    fn reordered_duplicates_and_stale_frames() {
        let frame = MediaFrame {
            channel: MediaChannel::video(12).unwrap(),
            sequence: 9,
            key: true,
            data: (0..100_000).map(|i| i as u8).collect(),
        };
        let mut packets = fragments(&frame, 1200).unwrap();
        packets.reverse();
        let mut r = Reassembler::default();
        assert!(r.push(&packets[0]).unwrap().is_none());
        let result = packets.iter().find_map(|p| r.push(p).unwrap()).unwrap();
        assert_eq!(result.data, frame.data);
        assert!(result.key);
        for p in packets {
            assert!(r.push(&p).unwrap().is_none());
        }
    }
    #[test]
    fn incomplete_frame_does_not_block_new_keyframe() {
        let old = MediaFrame {
            channel: MediaChannel::video(1).unwrap(),
            sequence: 1,
            key: false,
            data: vec![8; 4000],
        };
        let new = MediaFrame {
            channel: MediaChannel::video(1).unwrap(),
            sequence: 2,
            key: true,
            data: vec![9; 100],
        };
        let mut r = Reassembler::default();
        let p = fragments(&old, 1200).unwrap();
        r.push(&p[0]).unwrap();
        assert_eq!(
            r.push(&fragments(&new, 1200).unwrap()[0])
                .unwrap()
                .unwrap()
                .data,
            new.data
        );
        assert!(r.push(&p[1]).unwrap().is_none());
    }
    #[test]
    fn malicious_sizes_are_rejected() {
        let frame = MediaFrame {
            channel: MediaChannel::video(1).unwrap(),
            sequence: 1,
            key: true,
            data: vec![0; 100],
        };
        let mut p = fragments(&frame, 1200).unwrap()[0].to_vec();
        p[20..24].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(Reassembler::default().push(&p).is_err());
    }

    #[test]
    fn fec_recovers_missing_data_and_parity_with_reordering_and_duplicates() {
        for size in [1, 99, 1201, 100_123] {
            let frame = MediaFrame {
                channel: MediaChannel::video(7).unwrap(),
                sequence: 10,
                key: true,
                data: (0..size).map(|i| (i * 73 + (i >> 8)) as u8).collect(),
            };
            let packets = fragments_with_fec(&frame, 1201, 20).unwrap();
            assert!(packets.iter().all(|p| p.len() <= 1201));
            let count = u16::from_be_bytes(packets[0][26..28].try_into().unwrap()) as usize;
            let parity = packets.len() - count;
            let mut reassembler = Reassembler::default();
            let kept: Vec<_> = packets
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != 0 && !(parity > 2 && (*i == 2 || *i == count)))
                .map(|(_, p)| p)
                .rev()
                .collect();
            let mut result = None;
            for packet in kept.iter().chain(kept.iter()) {
                if let Some(frame) = reassembler.push(packet).unwrap() {
                    assert!(result.replace(frame).is_none());
                }
            }
            let result = result.unwrap();
            assert_eq!(result.data, frame.data);
            assert!(result.key);
            assert_eq!(reassembler.recovered_frames, 1);
        }
    }

    #[test]
    fn fec_does_not_decode_with_insufficient_shards_or_block_a_new_keyframe() {
        let mut frame = MediaFrame {
            channel: MediaChannel::video(7).unwrap(),
            sequence: 10,
            key: false,
            data: vec![3; 10_000],
        };
        let packets = fragments_with_fec(&frame, 1200, 20).unwrap();
        let count = u16::from_be_bytes(packets[0][26..28].try_into().unwrap()) as usize;
        let mut reassembler = Reassembler::default();
        for packet in packets.iter().skip(1).take(count - 1) {
            assert!(reassembler.push(packet).unwrap().is_none());
        }
        frame.sequence += 1;
        frame.key = true;
        let result = fragments_with_fec(&frame, 1200, 20)
            .unwrap()
            .iter()
            .find_map(|p| reassembler.push(p).unwrap())
            .unwrap();
        assert_eq!(result.data, frame.data);
        assert_eq!(reassembler.recovered_frames, 0);
        assert!(reassembler.push(&packets[0]).unwrap().is_none());
    }

    #[test]
    fn hevc_encoders_and_4k_fec_frames_validate_and_recover() {
        for encoder in [
            "auto",
            "hevc",
            "av1",
            "h264_vaapi",
            "hevc_vaapi",
            "av1_vaapi",
            "h264_qsv",
            "hevc_qsv",
            "av1_qsv",
            "h264_nvenc",
            "hevc_nvenc",
            "av1_nvenc",
            "libx264",
        ] {
            let req = StreamRequest {
                profile: true,
                selection: Selection::Layout,
                fps: 60,
                auto_fps: false,
                bitrate: 50_000,
                auto_bitrate: false,
                adaptive_bitrate: false,
                fec: 20,
                qp: None,
                encoder: encoder.into(),
                audio: false,
                input: false,
                local_isolated_input: false,
                bit10: false,
                hdr: false,
                yuv444: false,
                intra_refresh: false,
                capture: String::new(),
                quality: String::new(),
                mirror_guard: true,
                clipboard: true,
                gamepad: false,
            };
            req.validate().unwrap();
        }
        // Simulate a 250 KB 4K keyframe with 20% FEC and 10% packet loss.
        let frame = MediaFrame {
            channel: MediaChannel::video(1).unwrap(),
            sequence: 1,
            key: true,
            data: (0..250_000).map(|i| ((i * 31) ^ (i >> 5)) as u8).collect(),
        };
        let packets = fragments_with_fec(&frame, 1200, 20).unwrap();
        let mut reassembler = Reassembler::default();
        let mut recovered = None;
        for (i, p) in packets.iter().enumerate() {
            if i % 10 == 0 {
                continue;
            }
            if let Some(done) = reassembler.push(p).unwrap() {
                recovered = Some(done);
            }
        }
        let recovered = recovered.expect("4K FEC recovery failed");
        assert_eq!(recovered.data, frame.data);
        assert_eq!(reassembler.recovered_frames, 1);
    }

    #[test]
    fn app_matching_handles_case_desktop_ids_and_unambiguous_titles() {
        let windows = vec![
            ("org.kde.konsole", "claude@laptop — Konsole"),
            ("quest-claude-voice-second", "Voice rules - Claude - Chromium"),
            ("quest-claude-voice-second", "Docs - Chromium"),
        ];
        // Reverse-DNS desktop ID matches both lower and upper case.
        assert_eq!(match_app_indices(&windows, "konsole"), vec![0]);
        assert_eq!(match_app_indices(&windows, "Konsole"), vec![0]);
        // Custom-profile Chromium matches both "Chromium" and "chromium" unambiguously.
        assert_eq!(match_app_indices(&windows, "Chromium"), vec![1, 2]);
        assert_eq!(match_app_indices(&windows, "chromium"), vec![1, 2]);
        // Exact match still works.
        assert_eq!(
            match_app_indices(&windows, "quest-claude-voice-second"),
            vec![1, 2]
        );
        // Ambiguous match across two distinct apps must not guess.
        let ambiguous = vec![
            ("chromium-work", "Work - Chromium"),
            ("chromium-personal", "Personal - Chromium"),
        ];
        assert!(match_app_indices(&ambiguous, "chromium").is_empty());
        assert_eq!(match_app_indices(&ambiguous, "chromium-work"), vec![0]);
    }

    #[test]
    fn fec_rejects_inconsistent_headers_and_unbounded_recovery() {
        let frame = MediaFrame {
            channel: MediaChannel::video(1).unwrap(),
            sequence: 1,
            key: true,
            data: vec![1; 10_000],
        };
        let packets = fragments_with_fec(&frame, 1200, 20).unwrap();
        let mut reassembler = Reassembler::default();
        reassembler.push(&packets[0]).unwrap();
        let mut bad = packets[1].to_vec();
        bad[31] = 21;
        assert!(reassembler.push(&bad).is_err());
        bad[31] = 255;
        assert!(Reassembler::default().push(&bad).is_err());
        bad[31] = 0;
        assert!(Reassembler::default().push(&bad).is_err());
    }

    #[test]
    fn speculative_early_loss_fires_mid_frame_and_on_abandoned_frame() {
        // Case A: Mid-frame loss exceeding FEC + reorder slack on an in-order 4K frame.
        let vid42 = NonZeroU64::new(42).unwrap();
        let frame = MediaFrame {
            channel: MediaChannel::Video(vid42),
            sequence: 1,
            key: false,
            data: vec![7; 60_000],
        };
        let packets = fragments_with_fec(&frame, 1200, 10).unwrap();
        let mut r = Reassembler::default();
        // Deliver first 5 packets in order, drop next 15 (exceeds 10% FEC + slack), then deliver #20.
        for p in &packets[0..5] {
            assert!(r.push(p).unwrap().is_none());
            assert_eq!(r.take_loss_signal(), None);
        }
        assert!(r.push(&packets[20]).unwrap().is_none());
        assert_eq!(r.take_loss_signal(), Some(vid42));
        // Only signals once per unrecoverable frame.
        assert!(r.push(&packets[21]).unwrap().is_none());
        assert_eq!(r.take_loss_signal(), None);

        // Case B: Abandoned incomplete frame followed by a newer non-keyframe immediately signals loss.
        let f2 = MediaFrame {
            channel: MediaChannel::Video(vid42),
            sequence: 2,
            key: false,
            data: vec![8; 6_000],
        };
        let f3 = MediaFrame {
            channel: MediaChannel::Video(vid42),
            sequence: 3,
            key: false,
            data: vec![9; 6_000],
        };
        let mut r2 = Reassembler::default();
        let p2 = fragments(&f2, 1200).unwrap();
        let p3 = fragments(&f3, 1200).unwrap();
        r2.push(&p2[0]).unwrap();
        assert_eq!(r2.take_loss_signal(), None);
        r2.push(&p3[0]).unwrap();
        assert_eq!(r2.take_loss_signal(), Some(vid42));
    }

    #[test]
    fn stream_request_validates_auto_and_explicit_quality_modes() {
        let base = StreamRequest {
            selection: Selection::Layout,
            fps: 60,
            auto_fps: true,
            bitrate: 25_000,
            auto_bitrate: false,
            encoder: "auto".into(),
            capture: "auto".into(),
            qp: None,
            bit10: false,
            hdr: false,
            yuv444: false,
            intra_refresh: false,
            quality: "auto".into(),
            audio: false,
            input: false,
            local_isolated_input: false,
            adaptive_bitrate: false,
            fec: 0,
            profile: false,
            mirror_guard: false,
            clipboard: false,
            gamepad: false,
        };
        for q in ["", "auto", "fast", "balanced", "high"] {
            let mut req = base.clone();
            req.quality = q.into();
            assert!(req.validate().is_ok(), "quality={q:?} should validate");
        }
        let mut bad = base;
        bad.quality = "ultra".into();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn capability_negotiation_clamps_unnegotiated_features_and_skips_unknown_messages() {
        assert!(
            APP_VERSION.starts_with(env!("CARGO_PKG_VERSION")),
            "APP_VERSION should start with cargo package version: {APP_VERSION}"
        );

        let caps = NegotiatedCapabilities::negotiate(
            LOCAL_CAPABILITIES,
            &[cap::MONITORS.into(), cap::STATUS.into(), cap::TOUCH.into(), "future_cap".into()],
        );
        assert!(caps.has(cap::MONITORS));
        assert!(caps.has(cap::STATUS));
        assert!(caps.has(cap::TOUCH));
        assert!(!caps.has(cap::APPS));
        assert!(!caps.has(cap::FEC));
        assert!(caps.peer_only.contains("future_cap"));
        assert!(caps.local_only.contains(cap::APPS));

        // Verify Input::Touch round-trips cleanly with both full and omitted optional contact metadata.
        let touch_full = Input::Touch {
            source: 42,
            id: 2,
            phase: TouchPhase::Motion,
            x: 640,
            y: 360,
            major: Some(24),
            minor: Some(18),
            orientation: Some(-150),
            pressure: Some(512),
        };
        let encoded = serde_json::to_string(&touch_full).unwrap();
        let decoded: Input = serde_json::from_str(&encoded).unwrap();
        assert!(matches!(
            decoded,
            Input::Touch {
                source: 42,
                id: 2,
                phase: TouchPhase::Motion,
                x: 640,
                y: 360,
                major: Some(24),
                minor: Some(18),
                orientation: Some(-150),
                pressure: Some(512),
            }
        ));
        let minimal: Input = serde_json::from_str(
            r#"{"Touch":{"source":1,"id":0,"phase":"Down","x":10,"y":20}}"#,
        )
        .unwrap();
        assert!(matches!(
            minimal,
            Input::Touch {
                source: 1,
                id: 0,
                phase: TouchPhase::Down,
                x: 10,
                y: 20,
                major: None,
                minor: None,
                orientation: None,
                pressure: None,
            }
        ));

        let mut req = StreamRequest {
            selection: Selection::Layout,
            fps: 60,
            auto_fps: true,
            bitrate: 25_000,
            auto_bitrate: false,
            encoder: "hevc_vaapi".into(),
            capture: "future_backend".into(),
            qp: Some(24),
            bit10: true,
            hdr: true,
            yuv444: false,
            intra_refresh: true,
            quality: "ultra".into(),
            audio: false,
            input: false,
            local_isolated_input: false,
            adaptive_bitrate: false,
            fec: 20,
            profile: false,
            mirror_guard: true,
            clipboard: true,
            gamepad: true,
        };
        let warnings = req.sanitize_for_host(&caps).unwrap();
        assert!(!warnings.is_empty());
        assert_eq!(req.capture, "auto");
        assert_eq!(req.quality, "balanced");
        assert_eq!(req.encoder, "auto");
        assert_eq!(req.fec, 0);
        assert_eq!(req.qp, None);
        assert!(!req.bit10);
        assert!(!req.hdr);
        assert!(!req.intra_refresh);

        // Verify read_message_best_effort skips unrecognized variants and reads the next message.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut wire = Vec::new();
            let unknown_json = br#"{"FutureEvent":{"foo":123}}"#;
            wire.extend_from_slice(&(unknown_json.len() as u32).to_be_bytes());
            wire.extend_from_slice(unknown_json);
            let known_json = serde_json::to_vec(&ServerMessage::Apps(vec!["firefox".into()])).unwrap();
            wire.extend_from_slice(&(known_json.len() as u32).to_be_bytes());
            wire.extend_from_slice(&known_json);

            let mut cursor = std::io::Cursor::new(wire);
            let first: Option<ServerMessage> = read_message_best_effort(&mut cursor).await.unwrap();
            assert!(first.is_none());
            let second: Option<ServerMessage> = read_message_best_effort(&mut cursor).await.unwrap();
            assert!(matches!(second, Some(ServerMessage::Apps(apps)) if apps == vec!["firefox"]));
        });
    }

    #[test]
    fn negotiate_fps_matches_viewer_host_and_explicit_overrides() {
        // Auto mode picks min(viewer_hz, host_hz) when host refresh is known.
        assert_eq!(negotiate_fps(60, true, Some(144)), 60);
        assert_eq!(negotiate_fps(144, true, Some(60)), 60);
        assert_eq!(negotiate_fps(144, true, Some(144)), 144);
        assert_eq!(negotiate_fps(120, true, Some(144)), 120);
        assert_eq!(negotiate_fps(60, true, Some(30)), 30);
        // Headless / unknown host refresh falls back to viewer's probed rate.
        assert_eq!(negotiate_fps(144, true, None), 144);
        assert_eq!(negotiate_fps(60, true, Some(0)), 60);
        // Explicit --fps always wins regardless of host refresh rate.
        assert_eq!(negotiate_fps(90, false, Some(60)), 90);
        assert_eq!(negotiate_fps(30, false, Some(144)), 30);

        // Older peers omitting `auto_fps` and `refresh_hz` deserialize cleanly with safe defaults.
        let legacy_req: StreamRequest = serde_json::from_str(
            r#"{"selection":"Layout","fps":60,"bitrate":12000,"encoder":"auto","audio":false,"input":false}"#,
        )
        .unwrap();
        assert!(!legacy_req.auto_fps);
        assert!(!legacy_req.auto_bitrate);
        assert!(!legacy_req.gamepad);
        let legacy_src: Source = serde_json::from_str(
            r#"{"id":1,"title":"DP-0","app":"","kind":"screen","x":0,"y":0,"width":3840,"height":2160,"parent":null}"#,
        )
        .unwrap();
        assert_eq!(legacy_src.refresh_hz, None);
    }

    #[test]
    fn match_screen_locker_identifies_lockers_without_false_positives() {
        assert_eq!(match_screen_locker("i3lock\0i3lock", "", None), Some("i3lock"));
        assert_eq!(match_screen_locker("i3lock-color", "", None), Some("i3lock"));
        assert_eq!(
            match_screen_locker("kscreenlocker_greet\0kscreenlocker_greet", "", None),
            Some("kscreenlocker")
        );
        assert_eq!(match_screen_locker("", "xsecurelock", None), Some("xsecurelock"));
        assert_eq!(match_screen_locker("", "", Some("slock\n")), Some("slock"));
        assert_eq!(match_screen_locker("swaylock", "", None), Some("swaylock"));
        assert_eq!(match_screen_locker("hyprlock", "", None), Some("hyprlock"));

        // Must NOT false-positive on normal applications or titles containing substrings.
        assert_eq!(match_screen_locker("firefox\0Firefox", "Clock - Firefox", None), None);
        assert_eq!(match_screen_locker("calock\0Calock", "analock", None), None);
        assert_eq!(match_screen_locker("konsole\0konsole", "bash", Some("konsole")), None);
    }

    #[test]
    fn rect_intersects_any_and_place_window_inside_bounds_handle_offscreen_edges() {
        let dual = vec![(0, 0, 1920, 1080), (1920, 0, 1920, 1440)];
        // Visible & partially off-screen (1px overlap counts as visible).
        assert!(rect_intersects_any(100, 100, 800, 600, &dual));
        assert!(rect_intersects_any(-799, 100, 800, 600, &dual));
        assert!(rect_intersects_any(3839, 1439, 400, 300, &dual));
        // Touching edge with 0px overlap is strictly off-screen.
        assert!(!rect_intersects_any(-800, 100, 800, 600, &dual));
        assert!(!rect_intersects_any(3840, 0, 800, 600, &dual));
        assert!(!rect_intersects_any(0, -600, 800, 600, &dual));
        // Dead space below shorter left monitor (y >= 1080, x < 1920).
        assert!(!rect_intersects_any(100, 1100, 800, 300, &dual));
        // Extreme parked coordinates must not overflow.
        assert!(!rect_intersects_any(-100_000, -100_000, 800, 600, &dual));
        assert!(!rect_intersects_any(i32::MAX - 10, 0, 800, 600, &dual));
        // Zero-size window is never visible; empty bounds safely defaults to true.
        assert!(!rect_intersects_any(100, 100, 0, 600, &dual));
        assert!(rect_intersects_any(100, 100, 800, 600, &[]));

        // Placement centers normal windows and clamps oversized windows into the target monitor.
        assert_eq!(
            place_window_inside_bounds(800, 600, (1920, 0, 1920, 1080)),
            (2480, 240, 800, 600)
        );
        assert_eq!(
            place_window_inside_bounds(4000, 3000, (0, 0, 1920, 1080)),
            (0, 0, 1920, 1080)
        );
    }

    #[test]
    fn resolve_effective_selection_hands_off_app_and_window_to_lock_screen_and_restores_on_unlock() {
        let mk = |id: u64, kind: &str, title: &str, app: &str, x: i32, y: i32, w: u32, h: u32, primary: bool| Source {
            id,
            title: title.into(),
            app: app.into(),
            kind: kind.into(),
            x,
            y,
            width: w,
            height: h,
            parent: None,
            primary,
            refresh_hz: Some(60),
        };
        let layout = mk(1, "layout", "Full screen layout", "", 0, 0, 3840, 1080, false);
        let mon0 = mk(10, "screen", "DP-0", "", 0, 0, 1920, 1080, true);
        let mon1 = mk(11, "screen", "DP-1", "", 1920, 0, 1920, 1080, false);
        let win_on_mon1 = mk(100, "window", "Firefox", "firefox", 2100, 150, 1000, 700, false);
        let all = vec![layout.clone(), mon0.clone(), mon1.clone(), win_on_mon1.clone()];

        // 1. Unlocked --app streams the app window.
        let (eff, st) = resolve_effective_selection(
            &Selection::App("firefox".into()),
            &all,
            vec![win_on_mon1.clone()],
            None,
            false,
            StreamStatus::WaitingForApp { app: "firefox".into() },
        );
        assert_eq!(eff, vec![win_on_mon1.clone()]);
        assert_eq!(st, StreamStatus::Active);

        // 2. Locked --app MUST NOT leak app window; substitutes the monitor containing the app!
        let (eff, st) = resolve_effective_selection(
            &Selection::App("firefox".into()),
            &all,
            vec![win_on_mon1.clone()],
            Some("i3lock".into()),
            false,
            StreamStatus::Active,
        );
        assert_eq!(eff, vec![mon1.clone()]);
        assert_eq!(st, StreamStatus::ScreenLocked { locker: "i3lock".into() });

        // 3. Locked --window while window is minimized falls back to primary monitor so user can unlock.
        let (eff, st) = resolve_effective_selection(
            &Selection::Window(100),
            &all,
            Vec::new(),
            Some("kscreenlocker".into()),
            false,
            StreamStatus::WindowMinimized { id: 100, title: "Firefox".into() },
        );
        assert_eq!(eff, vec![mon0.clone()]);
        assert_eq!(st, StreamStatus::ScreenLocked { locker: "kscreenlocker".into() });

        // 4. Locked + DPMS asleep on --app still substitutes lock display (never leaks app) and reports DisplayAsleep.
        let (eff, st) = resolve_effective_selection(
            &Selection::App("firefox".into()),
            &all,
            vec![win_on_mon1.clone()],
            Some("i3lock".into()),
            true,
            StreamStatus::Active,
        );
        assert_eq!(eff, vec![mon1.clone()]);
        assert_eq!(st, StreamStatus::DisplayAsleep);

        // 5. Locked on disconnected --screen falls back to primary monitor so user can still unlock.
        let (eff, st) = resolve_effective_selection(
            &Selection::Screen("HDMI-9".into()),
            &all,
            Vec::new(),
            Some("i3lock".into()),
            false,
            StreamStatus::ScreenUnavailable { name: "HDMI-9".into() },
        );
        assert_eq!(eff, vec![mon0.clone()]);
        assert_eq!(st, StreamStatus::ScreenLocked { locker: "i3lock".into() });

        // 6. Unlocked again on disconnected --screen restores ScreenUnavailable.
        let (eff, st) = resolve_effective_selection(
            &Selection::Screen("HDMI-9".into()),
            &all,
            Vec::new(),
            None,
            false,
            StreamStatus::ScreenUnavailable { name: "HDMI-9".into() },
        );
        assert!(eff.is_empty());
        assert_eq!(st, StreamStatus::ScreenUnavailable { name: "HDMI-9".into() });
    }

    #[test]
    fn resolve_effective_selection_randomized_invariants_never_leak_windows_while_locked() {
        let mk = |id: u64, kind: &str, title: &str, app: &str, x: i32, primary: bool| Source {
            id,
            title: title.into(),
            app: app.into(),
            kind: kind.into(),
            x,
            y: 0,
            width: 1920,
            height: 1080,
            parent: None,
            primary,
            refresh_hz: Some(60),
        };
        let layout = mk(1, "layout", "Full screen layout", "", 0, false);
        let mon0 = mk(10, "screen", "DP-0", "", 0, true);
        let mon1 = mk(11, "screen", "DP-1", "", 1920, false);
        let win = mk(100, "window", "App", "app", 2000, false);
        let all = vec![layout.clone(), mon0.clone(), mon1.clone(), win.clone()];

        let mut seed: u64 = 0x10c4_5c2e_cafe_9876;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for step in 0..1000 {
            let selection = match next() % 4 {
                0 => Selection::App("app".into()),
                1 => Selection::Window(100),
                2 => Selection::Screen(if next() % 2 == 0 { "DP-0" } else { "HDMI-OFF" }.into()),
                _ => Selection::Layout,
            };
            let locked = (next() % 2) == 0;
            let asleep = (next() % 3) == 0;
            let has_match = (next() % 2) == 0;
            let selected = if !has_match {
                Vec::new()
            } else {
                match &selection {
                    Selection::App(_) | Selection::Window(_) => vec![win.clone()],
                    Selection::Screen(n) if n == "DP-0" => vec![mon0.clone()],
                    Selection::Screen(_) => Vec::new(),
                    Selection::Layout => vec![layout.clone()],
                }
            };
            let empty_st = match &selection {
                Selection::App(a) => StreamStatus::AppMinimized { app: a.clone() },
                Selection::Window(id) => StreamStatus::WindowMinimized { id: *id, title: "App".into() },
                Selection::Screen(n) => StreamStatus::ScreenUnavailable { name: n.clone() },
                Selection::Layout => StreamStatus::ScreenUnavailable { name: "layout".into() },
            };
            let (eff, st) = resolve_effective_selection(
                &selection,
                &all,
                selected.clone(),
                locked.then(|| "i3lock".into()),
                asleep,
                empty_st.clone(),
            );
            if locked {
                assert!(
                    eff.iter().all(|s| s.kind != "window"),
                    "step {step}: leaked window source while locked: {eff:?}"
                );
                assert!(
                    !eff.is_empty(),
                    "step {step}: locked session must provide a display source to unlock"
                );
                if asleep {
                    assert_eq!(st, StreamStatus::DisplayAsleep);
                } else {
                    assert!(matches!(st, StreamStatus::ScreenLocked { .. }));
                }
            } else {
                assert_eq!(eff, selected, "step {step}: unlocked selection mismatch");
                if selected.is_empty() {
                    assert_eq!(st, empty_st);
                } else if asleep {
                    assert_eq!(st, StreamStatus::DisplayAsleep);
                } else {
                    assert_eq!(st, StreamStatus::Active);
                }
            }
        }
    }

    #[test]
    fn stream_status_log_summary_is_human_readable_for_every_variant() {
        assert_eq!(StreamStatus::Active.log_summary(), "active");
        assert_eq!(
            StreamStatus::WindowMinimized {
                id: 0x42,
                title: "ChatGPT".into()
            }
            .log_summary(),
            "window minimized or hidden: ChatGPT (0x42)"
        );
        assert_eq!(
            StreamStatus::WindowMinimized {
                id: 0x42,
                title: String::new()
            }
            .log_summary(),
            "window minimized or hidden (0x42)"
        );
        assert_eq!(
            StreamStatus::WindowClosed { id: 0x7 }.log_summary(),
            "window closed (0x7)"
        );
        assert_eq!(
            StreamStatus::AppMinimized {
                app: "Firefox".into()
            }
            .log_summary(),
            "application minimized or hidden: Firefox"
        );
        assert_eq!(
            StreamStatus::WaitingForApp {
                app: "Firefox".into()
            }
            .log_summary(),
            "waiting for application: Firefox"
        );
        assert_eq!(
            StreamStatus::ScreenUnavailable {
                name: "DP-1".into()
            }
            .log_summary(),
            "display unavailable: DP-1"
        );
        assert_eq!(
            StreamStatus::ScreenLocked {
                locker: "i3lock".into()
            }
            .log_summary(),
            "screen locked (i3lock)"
        );
        assert_eq!(
            StreamStatus::ScreenLocked {
                locker: String::new()
            }
            .log_summary(),
            "screen locked"
        );
        assert_eq!(
            StreamStatus::DisplayAsleep.log_summary(),
            "display asleep (DPMS)"
        );
        assert_eq!(
            StreamStatus::CaptureRetrying {
                detail: "DXGI_ERROR_ACCESS_LOST".into()
            }
            .log_summary(),
            "capture paused (retrying): DXGI_ERROR_ACCESS_LOST"
        );
        assert_eq!(
            StreamStatus::CaptureRetrying {
                detail: String::new()
            }
            .log_summary(),
            "capture paused (retrying)"
        );
        assert!(
            StreamStatus::MirrorGuardPaused
                .log_summary()
                .contains("mirror guard")
        );
    }
}
