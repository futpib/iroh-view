#[cfg(unix)]
use crate::x11;
use crate::{
    audio,
    capture_types::{CaptureMode, CapturedFrame, DamagePoll},
    codec::{EncodeOptions, EncodeQuality, Encoder, PreparedFrame},
    connection,
    hub::{
        EncodeKey, HubOutput as Output, InputArbiter, MicClaim, SharedAudioHub,
        SharedClipboardHub, SharedMicHub, SharedWebcamHub, SingleFlightMap, ViewerId, WebcamClaim,
        bitrate_bucket_kbps,
    },
    protocol::*,
    webcam,
};
use anyhow::{Context, Result, ensure};
use iroh::{EndpointId, endpoint::Connection};
#[cfg(unix)]
use std::{
    fs::{File, OpenOptions},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::sync::{Semaphore, mpsc};

const IDLE_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(900);
/// Post-scene-change refinement burst target (~0.5 s at live FPS, clamped to 12..=30 frames)
/// so full-screen text switches (e.g. `htop` <-> `top`) sharpen from initial P-frame
/// quantization (~25-30 dB) up to crisp text (~38-50 dB) before dropping back to 1 Hz idle.
const REFINE_TRIGGER_QP: f64 = 28.0;
const REFINE_DONE_QP: f64 = 22.0;

fn refine_burst_frames(fps: u32) -> u8 {
    (fps / 2).clamp(12, 30) as u8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefineAction {
    /// Arm (or extend) the static refinement burst after a real screen change or keyframe.
    Arm(u8),
    /// Cancel remaining refinement early because the frame is already crisp.
    Cancel,
    /// Leave the capture thread's monotonic countdown untouched.
    Keep,
}

/// Pure refinement-burst policy evaluated after each encoded frame.
///
/// Termination guarantee:
/// - Only frames with real screen damage (`damaged == true`) or keyframes (`is_key`) can arm
///   refinement. Static refinement frames (`!damaged && !is_key`) NEVER re-arm, so the capture
///   thread's atomic countdown strictly terminates within `<= refine_burst_frames(fps)` (~0.5 s)
///   even under extreme bitrate constraints where QP stays high.
/// - As soon as a static refinement frame finishes crisp (`qp <= 22` with a small residual),
///   refinement cancels immediately so idle desktops drop straight back to 1 Hz keepalive.
#[allow(clippy::too_many_arguments)]
fn evaluate_refine_action(
    damaged: bool,
    is_key: bool,
    current_remaining: u8,
    bytes: usize,
    qp: Option<f64>,
    bitrate_kbps: u32,
    fps: u32,
    vbv_bytes: u32,
) -> RefineAction {
    let avg_frame_bytes =
        ((u64::from(bitrate_kbps) * 1000) / 8 / u64::from(fps.max(1))).max(1024) as usize;
    if damaged || is_key {
        let vbv_pressure = vbv_bytes > 0 && bytes >= (vbv_bytes as usize * 60 / 100);
        let high_qp = qp.is_some_and(|q| q >= REFINE_TRIGGER_QP);
        let big_scene_change = bytes >= avg_frame_bytes.saturating_mul(2);
        if high_qp || vbv_pressure || (qp.is_none() && big_scene_change) {
            return RefineAction::Arm(refine_burst_frames(fps));
        }
        return RefineAction::Keep;
    }
    if current_remaining == 0 {
        return RefineAction::Keep;
    }
    let crisp_qp = qp.is_some_and(|q| q <= REFINE_DONE_QP) && bytes <= avg_frame_bytes / 2;
    if crisp_qp {
        RefineAction::Cancel
    } else {
        RefineAction::Keep
    }
}

/// Pure host capture decision combining XDamage idle skipping, root map/unmap settle deferral,
/// post-scene-change quality refinement bursts, warmup frames, explicit keyframe requests
/// (including resume from viewer-hidden pause), and the ~1 Hz keepalive heartbeat.
fn should_capture_frame(
    idle_skip_enabled: bool,
    warmup_frames: u8,
    key_requested: bool,
    refine_remaining: u8,
    damaged: bool,
    settling: bool,
    since_last_capture: Duration,
) -> bool {
    if !idle_skip_enabled || warmup_frames > 0 || key_requested {
        return true;
    }
    if settling {
        return false;
    }
    damaged || refine_remaining > 0 || since_last_capture >= IDLE_KEEPALIVE_INTERVAL
}

struct PeerGrant {
    issued: Instant,
    app_version: Option<String>,
    capabilities: Vec<String>,
}
type Grants = Arc<Mutex<HashMap<EndpointId, PeerGrant>>>;
#[cfg(unix)]
struct Published {
    socket: PathBuf,
    info: PathBuf,
    _lock: File,
}
#[cfg(unix)]
impl Drop for Published {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_file(&self.info);
    }
}
#[cfg(windows)]
struct Published {
    info: PathBuf,
    _lock: crate::win32_desktop::SessionLock,
}
#[cfg(windows)]
impl Drop for Published {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.info);
    }
}
struct Stop(Arc<AtomicBool>);
impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}
struct ConnectionGuard(Connection);
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"session ended");
    }
}

struct HostMicSession {
    tx: Option<std::sync::mpsc::SyncSender<MediaFrame>>,
    thread: Option<std::thread::JoinHandle<()>>,
    source_name: String,
    description: String,
}

impl HostMicSession {
    fn start(client: EndpointId) -> Result<Self> {
        let mut vmic = audio::VirtualMic::new()?;
        let source_name = vmic.source_name().to_owned();
        let description = vmic.description().to_owned();
        let (tx, rx) = std::sync::mpsc::sync_channel::<MediaFrame>(8);
        let thread = std::thread::Builder::new()
            .name("mic-playback".into())
            .spawn(move || {
                let mut active = false;
                loop {
                    let frame = if active {
                        match rx.recv_timeout(audio::PLAYBACK_IDLE_TIMEOUT) {
                            Ok(frame) => frame,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                vmic.on_idle();
                                active = false;
                                continue;
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match rx.recv() {
                            Ok(frame) => frame,
                            Err(_) => break,
                        }
                    };
                    if let Err(e) = vmic.play(&frame) {
                        eprintln!("Viewer {client}: virtual microphone playback stopped ({e:#})");
                        break;
                    }
                    active = true;
                }
            })?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
            source_name,
            description,
        })
    }
}

impl Drop for HostMicSession {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Owns an active virtual-microphone session together with its exclusive [`MicClaim`].
/// Field declaration order guarantees `session` (and its PipeWire/WASAPI `VirtualMic`) is
/// completely torn down BEFORE `_claim` releases ownership back to [`SharedMicHub`], on every
/// exit path including `?` early returns and panics.
struct ActiveHostMic {
    session: HostMicSession,
    _claim: MicClaim,
}

struct HostWebcamSession {
    tx: Option<std::sync::mpsc::SyncSender<MediaFrame>>,
    thread: Option<std::thread::JoinHandle<()>>,
    device_name: String,
    description: String,
}

impl HostWebcamSession {
    fn start(client: EndpointId, width: u32, height: u32, fps: u32) -> Result<Self> {
        let mut vcam = webcam::VirtualWebcam::new(width, height, fps)?;
        let device_name = vcam.device_name().to_owned();
        let description = vcam.description().to_owned();
        let (tx, rx) = std::sync::mpsc::sync_channel::<MediaFrame>(4);
        let thread = std::thread::Builder::new()
            .name("webcam-playback".into())
            .spawn(move || {
                while let Ok(frame) = rx.recv() {
                    if let Err(e) = vcam.push(&frame) {
                        eprintln!("Viewer {client}: virtual webcam frame decode/write error ({e:#})");
                    }
                }
            })?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
            device_name,
            description,
        })
    }
}

impl Drop for HostWebcamSession {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Owns an active virtual-webcam session together with its exclusive [`WebcamClaim`].
/// Field declaration order guarantees `session` (and its PipeWire/`v4l2loopback` `VirtualWebcam`)
/// is completely torn down BEFORE `_claim` releases ownership back to [`SharedWebcamHub`].
struct ActiveHostWebcam {
    session: HostWebcamSession,
    _claim: WebcamClaim,
}
struct ReaderGuard(tokio::task::JoinHandle<()>);
impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

enum HostSession {
    #[cfg(unix)]
    X11(x11::Display),
    #[cfg(unix)]
    Wayland(crate::wayland::WaylandDisplay),
    #[cfg(windows)]
    Windows(crate::win32_host::Win32Display),
}

impl HostSession {
    fn open() -> Result<Self> {
        #[cfg(unix)]
        {
            if crate::desktop::is_wayland_host() {
                Ok(Self::Wayland(crate::wayland::WaylandDisplay::open()?))
            } else {
                Ok(Self::X11(x11::Display::open()?))
            }
        }
        #[cfg(windows)]
        {
            Ok(Self::Windows(crate::win32_host::Win32Display::open()?))
        }
    }

    fn name(&self) -> String {
        match self {
            #[cfg(unix)]
            Self::X11(d) => d.name(),
            #[cfg(unix)]
            Self::Wayland(d) => d.name(),
            #[cfg(windows)]
            Self::Windows(d) => d.name(),
        }
    }

    fn root(&self) -> u64 {
        match self {
            #[cfg(unix)]
            Self::X11(d) => d.root(),
            #[cfg(unix)]
            Self::Wayland(_) => 0,
            #[cfg(windows)]
            Self::Windows(d) => d.root(),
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

    fn display_kind_label(&self) -> &'static str {
        match self {
            #[cfg(unix)]
            Self::X11(_) => "X11 display",
            #[cfg(unix)]
            Self::Wayland(_) => "Wayland display",
            #[cfg(windows)]
            Self::Windows(_) => "Windows desktop",
        }
    }

    fn sources(&self) -> Result<Vec<Source>> {
        match self {
            #[cfg(unix)]
            Self::X11(d) => d.sources(),
            #[cfg(unix)]
            Self::Wayland(d) => d.sources(),
            #[cfg(windows)]
            Self::Windows(d) => d.sources(),
        }
    }

    fn resolve_selection(
        &self,
        selection: &Selection,
    ) -> Result<(Vec<Source>, Vec<Source>, StreamStatus)> {
        match self {
            #[cfg(unix)]
            Self::X11(d) => d.resolve_selection(selection),
            #[cfg(unix)]
            Self::Wayland(d) => d.resolve_selection(selection),
            #[cfg(windows)]
            Self::Windows(d) => d.resolve_selection(selection),
        }
    }

    fn is_screen_locked(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::X11(d) => d.is_screen_locked(),
            #[cfg(unix)]
            Self::Wayland(d) => d.is_screen_locked(),
            #[cfg(windows)]
            Self::Windows(d) => d.is_screen_locked(),
        }
    }

    fn wake_display(&self) -> Result<()> {
        match self {
            #[cfg(unix)]
            Self::X11(d) => d.wake_display(),
            #[cfg(unix)]
            Self::Wayland(d) => d.wake_display(),
            #[cfg(windows)]
            Self::Windows(d) => d.wake_display(),
        }
    }

    fn restore_window(&self, id: u64, maximize: bool) -> Result<()> {
        match self {
            #[cfg(unix)]
            Self::X11(d) => d.restore_window(id, maximize),
            #[cfg(unix)]
            Self::Wayland(d) => d.restore_window(id, maximize),
            #[cfg(windows)]
            Self::Windows(d) => d.restore_window(id, maximize),
        }
    }

    fn restore_app(&self, app: &str, maximize: bool) -> Result<usize> {
        match self {
            #[cfg(unix)]
            Self::X11(d) => d.restore_app(app, maximize),
            #[cfg(unix)]
            Self::Wayland(d) => d.restore_app(app, maximize),
            #[cfg(windows)]
            Self::Windows(d) => d.restore_app(app, maximize),
        }
    }
}

enum HostInputSink {
    #[cfg(unix)]
    X11(x11::InputSink),
    #[cfg(unix)]
    Wayland(crate::wayland::WaylandInputSink),
    #[cfg(windows)]
    Windows(crate::win32_host::Win32InputSink),
}

impl HostInputSink {
    fn open(isolated: bool, prefer_uinput: bool) -> Result<Self> {
        #[cfg(unix)]
        {
            if crate::desktop::is_wayland_host() {
                Ok(Self::Wayland(crate::wayland::WaylandInputSink::open()?))
            } else {
                Ok(Self::X11(x11::InputSink::new_with_options(
                    isolated,
                    prefer_uinput,
                )?))
            }
        }
        #[cfg(windows)]
        {
            let _ = (isolated, prefer_uinput);
            Ok(Self::Windows(crate::win32_host::Win32InputSink::open()?))
        }
    }

    fn on_sources_changed(&mut self) {
        #[cfg(unix)]
        if let Self::Wayland(w) = self {
            w.refresh_coordinates();
        }
    }

    fn set_stream_status(&mut self, status: &StreamStatus) {
        match self {
            #[cfg(unix)]
            Self::X11(x) => x.set_stream_status(status),
            #[cfg(unix)]
            Self::Wayland(w) => w.set_stream_status(status),
            #[cfg(windows)]
            Self::Windows(w) => w.set_stream_status(status),
        }
    }

    fn apply(&mut self, input: &Input, sources: &[Source]) {
        match self {
            #[cfg(unix)]
            Self::X11(x) => x.apply(input, sources),
            #[cfg(unix)]
            Self::Wayland(w) => w.apply(input, sources),
            #[cfg(windows)]
            Self::Windows(w) => w.apply(input, sources),
        }
    }
}

#[cfg(unix)]
async fn shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = async {
            if let Some(ref mut s) = term {
                s.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {}
    }
}

#[cfg(windows)]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(unix)]
async fn oneshot_shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = async {
            if let Some(ref mut s) = term { s.recv().await; } else { std::future::pending::<()>().await; }
        } => {}
        _ = async {
            if let Some(ref mut s) = hup { s.recv().await; } else { std::future::pending::<()>().await; }
        } => {}
    }
}

#[cfg(windows)]
async fn oneshot_shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(unix)]
pub async fn run(session: Option<String>, no_relay: bool) -> Result<()> {
    let display = HostSession::open()?;
    let name = session.unwrap_or(connection::session_name()?);
    connection::validate_session(&name)?;
    let dir = connection::runtime_dir()?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{name}.lock")))?;
    ensure!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "session already published"
    );
    let socket = connection::socket_path(&name)?;
    if socket.exists() {
        std::fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    let info = dir.join(format!("{name}.json"));
    std::fs::write(
        &info,
        serde_json::to_vec(&connection::SessionInfo {
            name: name.clone(),
            display: display.name(),
            root: display.root(),
        })?,
    )?;
    let _published = Published {
        socket,
        info,
        _lock: lock,
    };
    let display_name = display.name();
    let display_kind = display.display_kind_label();
    drop(display);
    let endpoint = connection::endpoint(no_relay).await?;
    if !no_relay {
        let _ = tokio::time::timeout(Duration::from_secs(3), endpoint.online()).await;
    }
    let grants: Grants = Arc::default();
    let hub = Arc::new(HostHub::new());
    let limit = Arc::new(Semaphore::new(8));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut client_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    eprintln!(
        "Publishing session {name}; {display_kind} {display_name}; version {APP_VERSION}; endpoint {}",
        endpoint.id()
    );
    eprintln!("Host ready: waiting for an authenticated viewer; video has not started.");
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            Some(_) = client_tasks.join_next(), if !client_tasks.is_empty() => {}
            accept = listener.accept() => {
                let (mut socket, _) = accept?;
                if socket.peer_cred()?.uid() != unsafe { libc::geteuid() } { continue; }
                let Ok(permit) = limit.clone().try_acquire_owned() else { continue };
                let grants = grants.clone(); let endpoint = endpoint.clone(); let name = name.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let result: Result<()> = async {
                        let request: BootstrapRequest = tokio::time::timeout(Duration::from_secs(5), read_message(&mut socket)).await??;
                        {
                            let mut grants = grants.lock().unwrap(); grants.retain(|_, g| g.issued.elapsed() < Duration::from_secs(30));
                            ensure!(grants.len() < 64, "too many pending authorizations");
                            grants.insert(request.client, PeerGrant {
                                issued: Instant::now(),
                                app_version: request.app_version,
                                capabilities: request.capabilities,
                            });
                        }
                        write_message(&mut socket, &BootstrapReply::new(endpoint.addr(), name)).await
                    }.await;
                    if let Err(e) = result { eprintln!("bootstrap: {e:#}"); }
                });
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let Ok(permit) = limit.clone().try_acquire_owned() else { incoming.refuse(); continue };
                let grants = grants.clone();
                let hub = hub.clone();
                let client_shutdown = shutdown_rx.clone();
                client_tasks.spawn(async move {
                    let _permit = permit;
                    let result: Result<()> = async {
                        let conn = tokio::time::timeout(Duration::from_secs(10), incoming).await??;
                        let grant = grants.lock().unwrap().remove(&conn.remote_id()).filter(|g| g.issued.elapsed() < Duration::from_secs(30));
                        let Some(grant) = grant else { conn.close(1u32.into(), b"SSH or local bootstrap required"); return Ok(()); };
                        serve(conn, hub, grant.app_version, grant.capabilities, client_shutdown).await
                    }.await;
                    if let Err(e) = result { eprintln!("client: {e:#}"); }
                });
            }
        }
    }
    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while client_tasks.join_next().await.is_some() {}
    })
    .await;
    endpoint.close().await;
    Ok(())
}

#[cfg(windows)]
pub async fn run(session: Option<String>, no_relay: bool) -> Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let display = HostSession::open()?;
    let name = session.unwrap_or(connection::session_name()?);
    connection::validate_session(&name)?;
    let dir = connection::runtime_dir()?;
    let lock = crate::win32_desktop::SessionLock::acquire(&name)?;
    let pipe = crate::win32_desktop::pipe_name(&name)?;
    let create_pipe = |first: bool| -> Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        let sd = crate::win32_desktop::UserSecurityDescriptor::current_user_only()?;
        let mut sa = sd.security_attributes();
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first)
            .reject_remote_clients(true);
        let server = unsafe {
            opts.create_with_security_attributes_raw(
                &pipe,
                (&mut sa as *mut windows::Win32::Security::SECURITY_ATTRIBUTES).cast(),
            )
        }
        .with_context(|| format!("failed to create named pipe {pipe}"))?;
        Ok(server)
    };
    let mut server = create_pipe(true)?;
    let info = dir.join(format!("{name}.json"));
    std::fs::write(
        &info,
        serde_json::to_vec(&connection::SessionInfo {
            name: name.clone(),
            display: display.name(),
            root: display.root(),
        })?,
    )?;
    let _published = Published { info, _lock: lock };
    let display_name = display.name();
    let display_kind = display.display_kind_label();
    drop(display);
    let endpoint = connection::endpoint(no_relay).await?;
    if !no_relay {
        let _ = tokio::time::timeout(Duration::from_secs(3), endpoint.online()).await;
    }
    let grants: Grants = Arc::default();
    let hub = Arc::new(HostHub::new());
    let limit = Arc::new(Semaphore::new(8));
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut client_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    eprintln!(
        "Publishing session {name}; {display_kind} {display_name}; version {APP_VERSION}; endpoint {}",
        endpoint.id()
    );
    eprintln!("Host ready: waiting for an authenticated viewer; video has not started.");
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            Some(_) = client_tasks.join_next(), if !client_tasks.is_empty() => {}
            connected = server.connect() => {
                connected?;
                let mut client_pipe = server;
                server = create_pipe(false)?;
                let Ok(permit) = limit.clone().try_acquire_owned() else { continue };
                let grants = grants.clone(); let endpoint = endpoint.clone(); let name = name.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let result: Result<()> = async {
                        let request: BootstrapRequest = tokio::time::timeout(Duration::from_secs(5), read_message(&mut client_pipe)).await??;
                        {
                            let mut grants = grants.lock().unwrap();
                            grants.retain(|_, g| g.issued.elapsed() < Duration::from_secs(30));
                            ensure!(grants.len() < 64, "too many pending authorizations");
                            grants.insert(request.client, PeerGrant {
                                issued: Instant::now(),
                                app_version: request.app_version,
                                capabilities: request.capabilities,
                            });
                        }
                        write_message(&mut client_pipe, &BootstrapReply::new(endpoint.addr(), name)).await
                    }.await;
                    if let Err(e) = result { eprintln!("bootstrap: {e:#}"); }
                });
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let Ok(permit) = limit.clone().try_acquire_owned() else { incoming.refuse(); continue };
                let grants = grants.clone();
                let hub = hub.clone();
                let client_shutdown = shutdown_rx.clone();
                client_tasks.spawn(async move {
                    let _permit = permit;
                    let result: Result<()> = async {
                        let conn = tokio::time::timeout(Duration::from_secs(10), incoming).await??;
                        let grant = grants.lock().unwrap().remove(&conn.remote_id()).filter(|g| g.issued.elapsed() < Duration::from_secs(30));
                        let Some(grant) = grant else { conn.close(1u32.into(), b"SSH or local bootstrap required"); return Ok(()); };
                        serve(conn, hub, grant.app_version, grant.capabilities, client_shutdown).await
                    }.await;
                    if let Err(e) = result { eprintln!("client: {e:#}"); }
                });
            }
        }
    }
    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while client_tasks.join_next().await.is_some() {}
    })
    .await;
    endpoint.close().await;
    Ok(())
}

/// Run an ephemeral, single-client host directly inside `iroh-view bootstrap` when no
/// persistent host session is published. Authorizes only the authenticated
/// `authorized_client`, writes `BootstrapReply` to stdout, serves that single connection
/// (`List` or `Subscribe`), and exits as soon as it ends.
pub async fn run_oneshot(
    authorized_client: EndpointId,
    viewer_version: Option<String>,
    viewer_capabilities: Vec<String>,
    no_relay: bool,
) -> Result<()> {
    let display = HostSession::open()?;
    let display_name = display.name();
    let display_kind = display.display_kind_label();
    drop(display);
    let endpoint = connection::endpoint(no_relay).await?;
    if !no_relay {
        let _ = tokio::time::timeout(Duration::from_secs(3), endpoint.online()).await;
    }
    let reply = BootstrapReply::new(endpoint.addr(), "oneshot".into());
    write_message(&mut tokio::io::stdout(), &reply).await?;
    eprintln!(
        "One-shot host ready; {display_kind} {display_name}; version {APP_VERSION}; endpoint {}; waiting for {authorized_client}",
        endpoint.id()
    );

    let shutdown = oneshot_shutdown_signal();
    tokio::pin!(shutdown);

    let (stdin_eof_tx, mut stdin_eof_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut stdin = tokio::io::stdin();
        let mut buf = [0u8; 64];
        loop {
            match stdin.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => (),
            }
        }
        let _ = stdin_eof_tx.send(());
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let authorized_conn = loop {
        tokio::select! {
            _ = &mut shutdown => break None,
            _ = &mut stdin_eof_rx => break None,
            _ = tokio::time::sleep_until(deadline) => {
                eprintln!("One-shot host timed out waiting for viewer {authorized_client}");
                break None;
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break None };
                let conn = match tokio::time::timeout(Duration::from_secs(10), incoming).await {
                    Ok(Ok(c)) => c,
                    _ => continue,
                };
                if conn.remote_id() != authorized_client {
                    conn.close(1u32.into(), b"SSH or local bootstrap required");
                    continue;
                }
                break Some(conn);
            }
        }
    };

    if let Some(conn) = authorized_conn {
        let hub = Arc::new(HostHub::new());
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let serve_fut = serve(conn, hub, viewer_version, viewer_capabilities, shutdown_rx);
        tokio::pin!(serve_fut);
        tokio::select! {
            result = &mut serve_fut => {
                if let Err(e) = result {
                    eprintln!("client: {e:#}");
                }
            }
            _ = &mut shutdown => {
                let _ = shutdown_tx.send(true);
                let _ = tokio::time::timeout(Duration::from_secs(5), serve_fut).await;
            }
        }
    }
    endpoint.close().await;
    Ok(())
}

/// Windows-only variant of [`run_oneshot`] launched into the active interactive console session
/// (`WinSta0\Default`, Session 1+) as `NT AUTHORITY\SYSTEM` by an ephemeral SCM launcher during
/// an SSH one-shot bootstrap. Reads the authenticated viewer's [`BootstrapRequest`] over a
/// single-use user-scoped Named Pipe, replies with the fresh one-shot Iroh [`BootstrapReply`],
/// serves that one connection (with full UAC / Winlogon streaming & input), and exits as soon as
/// the viewer disconnects.
#[cfg(windows)]
pub async fn run_oneshot_over_pipe(pipe_path: &str, no_relay: bool) -> Result<()> {
    use tokio::net::windows::named_pipe::ClientOptions;

    let deadline_pipe = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut pipe = loop {
        match ClientOptions::new().open(pipe_path) {
            Ok(c) => break c,
            Err(e) if e.raw_os_error() == Some(231 /* ERROR_PIPE_BUSY */) => {
                if tokio::time::Instant::now() >= deadline_pipe {
                    return Err(anyhow::anyhow!("timed out connecting to oneshot pipe {pipe_path}: {e}"));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => {
                return Err(anyhow::anyhow!("failed to open oneshot pipe {pipe_path}: {e}"));
            }
        }
    };

    let request: BootstrapRequest =
        tokio::time::timeout(Duration::from_secs(15), read_message(&mut pipe)).await??;
    let display = HostSession::open()?;
    let display_name = display.name();
    let display_kind = display.display_kind_label();
    drop(display);

    let endpoint = connection::endpoint(no_relay).await?;
    if !no_relay {
        let _ = tokio::time::timeout(Duration::from_secs(3), endpoint.online()).await;
    }
    let reply = BootstrapReply::new(endpoint.addr(), "oneshot".into());
    write_message(&mut pipe, &reply).await?;
    drop(pipe);

    let authorized_client = request.client;
    eprintln!(
        "One-shot SYSTEM host ready; {display_kind} {display_name}; version {APP_VERSION}; endpoint {}; waiting for {authorized_client}",
        endpoint.id()
    );

    let shutdown = oneshot_shutdown_signal();
    tokio::pin!(shutdown);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let authorized_conn = loop {
        tokio::select! {
            _ = &mut shutdown => break None,
            _ = tokio::time::sleep_until(deadline) => {
                eprintln!("One-shot SYSTEM host timed out waiting for viewer {authorized_client}");
                break None;
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break None };
                let conn = match tokio::time::timeout(Duration::from_secs(10), incoming).await {
                    Ok(Ok(c)) => c,
                    _ => continue,
                };
                if conn.remote_id() != authorized_client {
                    conn.close(1u32.into(), b"SSH or local bootstrap required");
                    continue;
                }
                break Some(conn);
            }
        }
    };

    if let Some(conn) = authorized_conn {
        let hub = Arc::new(HostHub::new());
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let serve_fut = serve(conn, hub, request.app_version, request.capabilities, shutdown_rx);
        tokio::pin!(serve_fut);
        tokio::select! {
            result = &mut serve_fut => {
                if let Err(e) = result {
                    eprintln!("client: {e:#}");
                }
            }
            _ = &mut shutdown => {
                let _ = shutdown_tx.send(true);
                let _ = tokio::time::timeout(Duration::from_secs(5), serve_fut).await;
            }
        }
    }
    endpoint.close().await;
    Ok(())
}

struct HostHub {
    next_viewer_id: AtomicU64,
    tracks: Arc<HostTrackHub>,
    audio: SharedAudioHub,
    clipboard: SharedClipboardHub,
    mic: SharedMicHub,
    webcam: SharedWebcamHub,
    input: InputArbiter,
}

impl HostHub {
    fn new() -> Self {
        Self {
            next_viewer_id: AtomicU64::new(1),
            tracks: Arc::new(HostTrackHub::new()),
            audio: SharedAudioHub::new(),
            clipboard: SharedClipboardHub::new(),
            mic: SharedMicHub::new(),
            webcam: SharedWebcamHub::new(),
            input: InputArbiter::new(),
        }
    }

    fn next_viewer_id(&self) -> ViewerId {
        ViewerId(self.next_viewer_id.fetch_add(1, Ordering::Relaxed))
    }
}

const MAX_FRAME_AGE: Duration = Duration::from_millis(50);
const SEND_BUDGET: Duration = Duration::from_millis(20);
const KEYFRAME_SEND_BUDGET: Duration = Duration::from_millis(100);
const BURST_PACE_THRESHOLD_BYTES: usize = 65_536;
const BURST_CHUNK_BYTES: usize = 32_768;

/// Compute burst chunk size (in packets) and inter-chunk pacing delay for oversized frames
/// (such as 4K IDR keyframes > 64 KB) on non-loopback links (RTT >= 2 ms) so shallow router/Wi-Fi
/// queues do not tail-drop recovery keyframes, while keeping loopback/P-frames at zero pacing delay.
fn burst_pacing_plan(
    total_bytes: usize,
    packet_count: usize,
    fps: u32,
    rtt: Duration,
) -> Option<(usize, Duration)> {
    if total_bytes <= BURST_PACE_THRESHOLD_BYTES
        || packet_count <= 2
        || rtt < Duration::from_millis(2)
    {
        return None;
    }
    let avg_pkt = (total_bytes / packet_count).max(1);
    let pkts_per_chunk = (BURST_CHUNK_BYTES / avg_pkt).clamp(4, packet_count);
    let chunks = packet_count.div_ceil(pkts_per_chunk);
    if chunks <= 1 {
        return None;
    }
    let frame_period = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
    let spread_budget = (frame_period / 3).min(Duration::from_millis(6));
    let gap = (spread_budget / (chunks as u32 - 1))
        .clamp(Duration::from_micros(200), Duration::from_micros(1500));
    Some((pkts_per_chunk, gap))
}

#[derive(Default)]
struct Delivery {
    started: bool,
    waiting: bool,
    last_request: Option<Instant>,
    capture_to_send: crate::metrics::Samples,
    enqueue: crate::metrics::Samples,
    expired: u64,
    timeouts: u64,
    dependent: u64,
}

impl Delivery {
    fn deadline(
        &mut self,
        frame: &MediaFrame,
        captured: Instant,
        enqueued: Instant,
        now: Instant,
    ) -> Option<Instant> {
        self.capture_to_send.record(now.duration_since(captured));
        // Initial and recovery keyframes must not be expired just because capture/encode took
        // longer than MAX_FRAME_AGE (e.g. CPU libx264 at 7680x2160), or the stream livelocks
        // with a permanently black viewer window.
        let needs_key = !frame.channel.is_audio() && frame.key && (!self.started || self.waiting);
        if needs_key {
            return Some(now + KEYFRAME_SEND_BUDGET);
        }
        // Expire frames that went stale waiting in the send queue, rather than penalizing
        // legitimate capture/encode time when no fresher frame is queued.
        if now >= enqueued + MAX_FRAME_AGE {
            self.expired += 1;
            self.waiting = !frame.channel.is_audio();
            return None;
        }
        if self.waiting && !frame.key {
            self.dependent += 1;
            return None;
        }
        Some((now + SEND_BUDGET).min(enqueued + MAX_FRAME_AGE))
    }

    fn request_recovery(&mut self, channel: MediaChannel, now: Instant) -> Option<u64> {
        let video_id = channel.video_id()?;
        if self.waiting
            && self
                .last_request
                .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(100))
        {
            self.last_request = Some(now);
            Some(video_id.get())
        } else {
            None
        }
    }

    fn delivered(&mut self, key: bool) {
        if key {
            self.waiting = false;
            self.last_request = None;
        }
    }
}
struct EncodeJob {
    prepared: PreparedFrame,
    capture_start: Instant,
    prepare_elapsed: Duration,
    damaged: bool,
}

#[derive(Default)]
struct TrackMetrics {
    capture_time: crate::metrics::Samples,
    encode_time: crate::metrics::Samples,
    color_convert: crate::metrics::Samples,
    hw_upload: crate::metrics::Samples,
    hw_import: crate::metrics::Samples,
    submit: crate::metrics::Samples,
    receive: crate::metrics::Samples,
    frame_bytes: crate::metrics::ScalarSamples,
    encoded_qp: crate::metrics::ScalarSamples,
    keyframes: u64,
    idle_skipped: u64,
    refine_frames: u64,
    vbv_kbytes: u32,
    producer_drops: u64,
    error: Option<String>,
}

enum CaptureBackend {
    #[cfg(unix)]
    X11(x11::Capture),
    #[cfg(unix)]
    Kms {
        capture: crate::drm_kms::KmsCapture,
        mirror_guard: Option<crate::mirror_guard::X11MirrorGuard>,
        placeholder: Option<ffmpeg_next::frame::Video>,
        width: u32,
        height: u32,
        dpi_scale: f32,
        source_id: u64,
        source_kind: String,
    },
    #[cfg(unix)]
    PipeWire(crate::wayland::WaylandCapture),
    #[cfg(windows)]
    Windows(crate::win32_host::Win32Capture),
}

impl CaptureBackend {
    fn resolve_mode<'a>(requested: &'a str, env_cap: &'a str) -> &'a str {
        if !requested.is_empty() && requested != "auto" {
            requested
        } else if !env_cap.is_empty() {
            env_cap
        } else {
            "auto"
        }
    }

    fn wants_pipewire(requested: &str) -> bool {
        #[cfg(unix)]
        {
            let env_cap = std::env::var("IROH_VIEW_CAPTURE").unwrap_or_default();
            let mode = Self::resolve_mode(requested, &env_cap);
            mode == "pipewire" || (mode == "auto" && crate::desktop::is_wayland_host())
        }
        #[cfg(windows)]
        {
            let _ = requested;
            false
        }
    }

    fn open(
        source: &Source,
        fps: u32,
        gpu_mode: Option<CaptureMode>,
        requested: &str,
        mirror_guard: bool,
        cursor_metadata: bool,
    ) -> Result<Self> {
        let env_cap = std::env::var("IROH_VIEW_CAPTURE").unwrap_or_default();
        let mode = Self::resolve_mode(requested, &env_cap);
        #[cfg(windows)]
        {
            return Ok(Self::Windows(crate::win32_host::Win32Capture::open(
                source,
                fps,
                gpu_mode,
                mode,
                mirror_guard,
                cursor_metadata,
            )?));
        }
        #[cfg(unix)]
        {
            if mode == "pipewire" || (mode == "auto" && crate::desktop::is_wayland_host()) {
                let force_pipewire = mode == "pipewire";
                let wl_cap = if let Ok(wl) = crate::wayland::WaylandDisplay::open() {
                    crate::wayland::WaylandCapture::open_for_source(
                        &wl,
                        source,
                        fps,
                        gpu_mode.is_some(),
                        force_pipewire,
                        cursor_metadata,
                    )?
                } else {
                    crate::wayland::WaylandCapture::open_portal(fps, cursor_metadata)?
                };
                return Ok(Self::PipeWire(wl_cap));
            }
            if mode == "kms" {
                let kms_result = crate::drm_kms::KmsCapture::open(source.width, source.height);
                let kms = match kms_result {
                    Ok(kms) => Some(kms),
                    Err(e) if requested == "kms" => return Err(e),
                    Err(_) => None,
                };
                if let Some(capture) = kms {
                    let dpi_scale = x11::Display::open().ok().map_or(1.0, |d| {
                        d.dpi_scale_for_rect(source.x, source.y, source.width, source.height)
                    });
                    let guard = if mirror_guard {
                        crate::mirror_guard::Rect::new(
                            source.x,
                            source.y,
                            source.width,
                            source.height,
                        )
                        .and_then(|rect| crate::mirror_guard::X11MirrorGuard::open(rect).ok())
                    } else {
                        None
                    };
                    return Ok(Self::Kms {
                        capture,
                        mirror_guard: guard,
                        placeholder: None,
                        width: source.width & !1,
                        height: source.height & !1,
                        dpi_scale,
                        source_id: source.id,
                        source_kind: source.kind.clone(),
                    });
                }
            }
            Ok(Self::X11(x11::Capture::new(
                source,
                gpu_mode,
                mirror_guard,
            )?))
        }
    }

    fn frame(&mut self) -> Result<(CapturedFrame, Option<bool>)> {
        match self {
            #[cfg(unix)]
            Self::X11(c) => Ok((c.frame()?, None)),
            #[cfg(unix)]
            Self::Kms {
                capture,
                mirror_guard,
                placeholder,
                width,
                height,
                dpi_scale,
                source_id,
                source_kind,
            } => {
                let mut kms_paused_transition = None;
                if let Some(guard) = mirror_guard {
                    let blocked = !guard.masks().is_empty();
                    if let Some(active) = guard.take_transition() {
                        kms_paused_transition = Some(active);
                        if active {
                            eprintln!(
                                "Hall-of-mirrors guard: blanking KMS scanout while viewer overlaps {source_kind} 0x{source_id:x} (use --no-mirror-guard to disable)"
                            );
                        } else {
                            eprintln!(
                                "Hall-of-mirrors guard: resuming KMS scanout on {source_kind} 0x{source_id:x}"
                            );
                        }
                    }
                    if blocked {
                        let buf = placeholder.get_or_insert_with(|| {
                            let mut frame = ffmpeg_next::frame::Video::new(
                                ffmpeg_next::format::Pixel::BGRA,
                                *width,
                                *height,
                            );
                            let stride = frame.stride(0);
                            crate::mirror_guard::fill_bgra_placeholder(
                                frame.data_mut(0),
                                stride,
                                *width,
                                *height,
                                *dpi_scale,
                            );
                            frame
                        });
                        let mut out = ffmpeg_next::frame::Video::empty();
                        unsafe {
                            ensure!(
                                ffmpeg_next::ffi::av_frame_ref(out.as_mut_ptr(), buf.as_ptr()) >= 0,
                                "failed to reference mirror-guard placeholder frame"
                            );
                        }
                        return Ok((CapturedFrame::Cpu(out), kms_paused_transition));
                    }
                }
                Ok((
                    CapturedFrame::Gpu(capture.capture()?),
                    kms_paused_transition,
                ))
            }
            #[cfg(unix)]
            Self::PipeWire(pw) => Ok((pw.frame()?, None)),
            #[cfg(windows)]
            Self::Windows(w) => Ok((w.frame()?, None)),
        }
    }

    #[allow(dead_code)]
    fn disable_gpu(&mut self, error: &anyhow::Error) {
        match self {
            #[cfg(unix)]
            Self::X11(c) => c.disable_gpu(error),
            #[cfg(unix)]
            Self::PipeWire(pw) => pw.disable_gpu(error),
            #[cfg(unix)]
            Self::Kms { .. } => (),
            #[cfg(windows)]
            Self::Windows(_) => {
                let _ = error;
            }
        }
    }

    fn dimensions(&self) -> Option<(u32, u32)> {
        match self {
            #[cfg(unix)]
            Self::PipeWire(pw) => pw.dimensions(),
            #[cfg(unix)]
            Self::X11(_) | Self::Kms { .. } => None,
            #[cfg(windows)]
            Self::Windows(w) => w.dimensions(),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            #[cfg(unix)]
            Self::X11(c) => c.name(),
            #[cfg(unix)]
            Self::Kms { .. } => "DRM KMS DMA-BUF",
            #[cfg(unix)]
            Self::PipeWire(pw) => pw.name(),
            #[cfg(windows)]
            Self::Windows(w) => w.name(),
        }
    }

    fn take_damage(&mut self) -> Option<DamagePoll> {
        match self {
            #[cfg(unix)]
            Self::X11(c) => c.take_damage(),
            #[cfg(unix)]
            Self::PipeWire(pw) => pw.take_damage().map(|dirty| DamagePoll {
                dirty,
                settling: false,
            }),
            #[cfg(unix)]
            Self::Kms { .. } => None,
            #[cfg(windows)]
            Self::Windows(w) => w.take_damage(),
        }
    }

    fn reset_cursor(&mut self) {
        match self {
            #[cfg(unix)]
            Self::PipeWire(pw) => pw.reset_cursor(),
            #[cfg(unix)]
            Self::X11(_) | Self::Kms { .. } => (),
            #[cfg(windows)]
            Self::Windows(w) => w.reset_cursor(),
        }
    }

    fn current_cursor_shape(&self) -> Option<crate::cursor::CursorShapeData> {
        match self {
            #[cfg(unix)]
            Self::PipeWire(pw) => pw.current_cursor_shape(),
            #[cfg(unix)]
            Self::X11(_) | Self::Kms { .. } => None,
            #[cfg(windows)]
            Self::Windows(w) => w.current_cursor_shape(),
        }
    }

    fn poll_cursor(&mut self, source: &Source) -> Option<crate::cursor::CursorPoll> {
        match self {
            #[cfg(unix)]
            Self::PipeWire(pw) => pw.poll_cursor(source),
            #[cfg(unix)]
            Self::X11(_) | Self::Kms { .. } => None,
            #[cfg(windows)]
            Self::Windows(w) => w.poll_cursor(source),
        }
    }
}

#[derive(Clone, Debug)]
enum SharedTrackEvent {
    CaptureBackendChanged {
        source_id: u64,
        capture: String,
    },
    CaptureRetrying {
        detail: String,
    },
    CaptureRecovered,
    MirrorGuardPaused(bool),
    FatalError {
        source_id: u64,
        error: String,
    },
}

struct TrackSubscriber {
    viewer: ViewerId,
    sequence: Arc<AtomicU64>,
    tx: mpsc::Sender<Output>,
    status_tx: std::sync::mpsc::SyncSender<SharedTrackEvent>,
    send_cursor: bool,
}

#[derive(Clone)]
enum TrackSpawnErrInfo {
    Fatal(String),
    Transient(String),
}

enum TrackSpawnError {
    Fatal(anyhow::Error),
    Transient(anyhow::Error),
}

impl From<TrackSpawnErrInfo> for TrackSpawnError {
    fn from(err: TrackSpawnErrInfo) -> Self {
        match err {
            TrackSpawnErrInfo::Fatal(msg) => Self::Fatal(anyhow::anyhow!("{msg}")),
            TrackSpawnErrInfo::Transient(msg) => Self::Transient(anyhow::anyhow!("{msg}")),
        }
    }
}

struct SharedTrack {
    key: Mutex<EncodeKey>,
    source: Source,
    encoder_name: String,
    capture_name: Mutex<String>,
    qp: Option<u8>,
    low_power: bool,
    fps: u32,
    supports_live_bitrate: bool,
    gpu_conversion: bool,
    target_bitrate: AtomicU32,
    refine_remaining: Arc<AtomicU8>,
    warmup_frames: Arc<AtomicU8>,
    keyframe: Arc<AtomicBool>,
    subscribers: Arc<Mutex<Vec<TrackSubscriber>>>,
    metrics: Arc<Mutex<TrackMetrics>>,
    latest_cursor_shape: Arc<Mutex<Option<crate::cursor::CursorShapeData>>>,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    capture_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl SharedTrack {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.stop.load(Ordering::Acquire)
    }

    fn capture_name(&self) -> String {
        self.capture_name.lock().unwrap().clone()
    }

    fn bitrate(&self) -> u32 {
        self.target_bitrate.load(Ordering::Acquire)
    }

    fn subscriber_count(&self) -> usize {
        self.subscribers.lock().unwrap().len()
    }

    fn request_keyframe(&self) {
        self.keyframe.store(true, Ordering::Release);
        let _ = self.warmup_frames.fetch_max(1, Ordering::AcqRel);
    }

    fn try_add_subscriber(&self, sub: TrackSubscriber) -> std::result::Result<(), TrackSubscriber> {
        let cached_cursor = if sub.send_cursor {
            self.latest_cursor_shape.lock().unwrap().clone()
        } else {
            None
        };
        {
            let mut subs = self.subscribers.lock().unwrap();
            if !self.alive.load(Ordering::Acquire) || self.stop.load(Ordering::Acquire) {
                return Err(sub);
            }
            if let Some(shape) = cached_cursor {
                let _ = sub.tx.try_send(Output::Control(ServerMessage::CursorShape {
                    width: shape.width,
                    height: shape.height,
                    xhot: shape.xhot,
                    yhot: shape.yhot,
                    rgba: shape.rgba,
                }));
            }
            subs.retain(|s| s.viewer != sub.viewer);
            subs.push(sub);
        }
        // Wake idle-skip immediately and emit a fresh IDR keyframe for the joining/switching viewer.
        self.keyframe.store(true, Ordering::Release);
        let _ = self.warmup_frames.fetch_max(2, Ordering::AcqRel);
        Ok(())
    }

    /// Remove `viewer` and atomically mark the track dead (`alive = false`) under the
    /// `subscribers` lock if no subscribers remain, preventing a concurrent `try_add_subscriber`
    /// from attaching to a track that is entering teardown.
    fn remove_subscriber_and_mark_dead_if_empty(&self, viewer: ViewerId) -> bool {
        let mut subs = self.subscribers.lock().unwrap();
        subs.retain(|s| s.viewer != viewer);
        if subs.is_empty() {
            self.alive.store(false, Ordering::Release);
            true
        } else {
            false
        }
    }

    fn stop_and_join(&self) {
        self.alive.store(false, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.capture_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn(
        hub: Arc<HostTrackHub>,
        encode_key: EncodeKey,
        source: Source,
        bitrate: u32,
        initial_sub: TrackSubscriber,
    ) -> std::result::Result<Arc<Self>, TrackSpawnErrInfo> {
        let source_id = source.id;
        let (init_tx, init_rx) =
            std::sync::mpsc::sync_channel::<std::result::Result<Arc<Self>, TrackSpawnErrInfo>>(1);
        let (thread_slot_tx, thread_slot_rx) =
            std::sync::mpsc::sync_channel::<Arc<Self>>(1);

        let cap_thread = std::thread::Builder::new()
            .name(format!("video-capture-{source_id}"))
            .spawn(move || {
                let fps = encode_key.fps;
                let encoder_choice = encode_key.encoder_choice.clone();
                let capture_choice = encode_key.capture_choice.clone();
                let qp = encode_key.qp;
                let mirror_guard = encode_key.mirror_guard;
                let cursor_metadata = encode_key.cursor_metadata;
                let is_locked = encode_key.is_locked;
                let options = EncodeOptions {
                    bit10: encode_key.bit10,
                    hdr: encode_key.hdr,
                    yuv444: encode_key.yuv444,
                    intra_refresh: encode_key.intra_refresh,
                    quality: encode_key.quality,
                };
                let mut source = source;
                let is_window = source.kind == "window";
                let capture_is_transient = is_window
                    || is_locked
                    || !matches!(capture_choice.as_str(), "kms" | "pipewire");
                let map_capture_err = |e: anyhow::Error| {
                    if capture_is_transient && (is_window || is_locked) {
                        TrackSpawnErrInfo::Transient(format!("{e:#}"))
                    } else {
                        TrackSpawnErrInfo::Fatal(format!("{e:#}"))
                    }
                };
                let open_res: std::result::Result<_, TrackSpawnErrInfo> = (|| {
                    let (mut encoder, preparer, capture) =
                        if CaptureBackend::wants_pipewire(&capture_choice) {
                            let allow_dmabuf = if encoder_choice != "libx264" {
                                Some(CaptureMode::Dri3)
                            } else {
                                None
                            };
                            let mut capture = CaptureBackend::open(
                                &source,
                                fps,
                                allow_dmabuf,
                                &capture_choice,
                                mirror_guard,
                                cursor_metadata,
                            )
                            .map_err(map_capture_err)?;
                            if let Some((pw_w, pw_h)) = capture.dimensions()
                                && pw_w >= 2
                                && pw_h >= 2
                            {
                                source.width = pw_w;
                                source.height = pw_h;
                            }
                            let mut encoder = Encoder::new_with_options(
                                source.width,
                                source.height,
                                fps,
                                bitrate,
                                &encoder_choice,
                                qp,
                                options,
                            )
                            .map_err(|e| TrackSpawnErrInfo::Fatal(format!("{e:#}")))?;
                            let preparer = encoder
                                .take_preparer()
                                .context("encoder missing frame preparer")
                                .map_err(|e| TrackSpawnErrInfo::Fatal(format!("{e:#}")))?;
                            if !preparer.gpu_conversion() {
                                capture.disable_gpu(&anyhow::anyhow!(
                                    "encoder {} uses CPU input frames",
                                    encoder.name
                                ));
                            }
                            (encoder, preparer, capture)
                        } else {
                            #[cfg(unix)]
                            let prefer_x11_glx = {
                                let env_cap = std::env::var("IROH_VIEW_CAPTURE").unwrap_or_default();
                                let effective_capture_mode =
                                    CaptureBackend::resolve_mode(&capture_choice, &env_cap);
                                let env_gpu_capture = std::env::var("IROH_VIEW_GPU_CAPTURE").ok();
                                crate::capture_gpu::x11_glx_tfp_policy(
                                    env_gpu_capture.as_deref(),
                                    effective_capture_mode,
                                    crate::desktop::is_wayland_host(),
                                    crate::capture_gpu::x11_drm_vendor(),
                                )
                            };
                            #[cfg(windows)]
                            let prefer_x11_glx = false;
                            let mut encoder = Encoder::new_with_options_and_glx(
                                source.width,
                                source.height,
                                fps,
                                bitrate,
                                &encoder_choice,
                                qp,
                                options,
                                prefer_x11_glx,
                            )
                            .map_err(|e| TrackSpawnErrInfo::Fatal(format!("{e:#}")))?;
                            let preparer = encoder
                                .take_preparer()
                                .context("encoder missing frame preparer")
                                .map_err(|e| TrackSpawnErrInfo::Fatal(format!("{e:#}")))?;
                            let gpu_mode = if preparer.prefers_x11_glx_pixmap() {
                                Some(CaptureMode::X11Pixmap)
                            } else if preparer.gpu_conversion() {
                                Some(CaptureMode::Dri3)
                            } else {
                                None
                            };
                            let capture = CaptureBackend::open(
                                &source,
                                fps,
                                gpu_mode,
                                &capture_choice,
                                mirror_guard,
                                cursor_metadata,
                            )
                            .map_err(map_capture_err)?;
                            (encoder, preparer, capture)
                        };

                    let source_channel = MediaChannel::video(source.id)
                        .map_err(|e| TrackSpawnErrInfo::Fatal(format!("{e:#}")))?;
                    let encoder_name = encoder.name.clone();
                    let initial_capture_name = capture.name().to_owned();
                    let low_power = encoder.low_power;
                    let actual_qp = encoder.qp;
                    let actual_bitrate = encoder.bitrate;
                    let supports_live_bitrate = encoder.supports_live_bitrate();
                    let gpu_conversion = preparer.gpu_conversion();
                    let vbv_kbytes = encoder.vbv_bytes() / 1024;

                    let shared = Arc::new(Self {
                        key: Mutex::new(encode_key),
                        source: source.clone(),
                        encoder_name,
                        capture_name: Mutex::new(initial_capture_name),
                        qp: actual_qp,
                        low_power,
                        fps,
                        supports_live_bitrate,
                        gpu_conversion,
                        target_bitrate: AtomicU32::new(actual_bitrate),
                        refine_remaining: Arc::new(AtomicU8::new(0)),
                        warmup_frames: Arc::new(AtomicU8::new(5)),
                        keyframe: Arc::new(AtomicBool::new(true)),
                        subscribers: Arc::new(Mutex::new(vec![initial_sub])),
                        metrics: Arc::new(Mutex::new(TrackMetrics {
                            vbv_kbytes,
                            ..Default::default()
                        })),
                        latest_cursor_shape: Arc::new(Mutex::new(None)),
                        stop: Arc::new(AtomicBool::new(false)),
                        alive: Arc::new(AtomicBool::new(true)),
                        capture_thread: Mutex::new(None),
                    });

                    let (encode_tx, encode_rx) = std::sync::mpsc::sync_channel::<EncodeJob>(1);
                    let shared_enc = shared.clone();
                    let encode_thread = std::thread::Builder::new()
                        .name(format!("video-encode-{source_id}"))
                        .spawn(move || {
                            let mut last_pressure_log: Option<Instant> = None;
                            while let Ok(job) = encode_rx.recv() {
                                if shared_enc.stop.load(Ordering::Acquire) {
                                    break;
                                }
                                let desired_bitrate =
                                    shared_enc.target_bitrate.load(Ordering::Acquire);
                                if desired_bitrate != encoder.bitrate {
                                    encoder.set_bitrate(desired_bitrate);
                                }
                                let force_key = shared_enc.keyframe.swap(false, Ordering::AcqRel);
                                let enc_start = Instant::now();
                                let packets =
                                    match encoder.encode_prepared(job.prepared, force_key) {
                                        Ok(p) => p,
                                        Err(e) => {
                                            shared_enc.metrics.lock().unwrap().error =
                                                Some(format!("{e:#}"));
                                            break;
                                        }
                                    };
                                let total_encode = job.prepare_elapsed + enc_start.elapsed();
                                let mut dropped = false;
                                let enqueued = Instant::now();
                                let vbv_bytes = encoder.vbv_bytes();
                                if !packets.is_empty() && encoder.qp.is_none() {
                                    let any_key = packets.iter().any(|(k, _)| *k);
                                    let cur_refine =
                                        shared_enc.refine_remaining.load(Ordering::Acquire);
                                    let next_refine = match evaluate_refine_action(
                                        job.damaged,
                                        any_key,
                                        cur_refine,
                                        encoder.last_packet_bytes,
                                        encoder.last_packet_qp,
                                        encoder.bitrate,
                                        fps,
                                        vbv_bytes,
                                    ) {
                                        RefineAction::Arm(burst) => {
                                            let target = cur_refine.max(burst);
                                            shared_enc
                                                .refine_remaining
                                                .store(target, Ordering::Release);
                                            target
                                        }
                                        RefineAction::Cancel => {
                                            shared_enc
                                                .refine_remaining
                                                .store(0, Ordering::Release);
                                            0
                                        }
                                        RefineAction::Keep => cur_refine,
                                    };
                                    let high_qp =
                                        encoder.last_packet_qp.is_some_and(|q| q >= 34.0);
                                    let near_vbv = vbv_bytes > 0
                                        && encoder.last_packet_bytes
                                            >= (vbv_bytes as usize * 80 / 100);
                                    if (high_qp || near_vbv)
                                        && last_pressure_log
                                            .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
                                    {
                                        last_pressure_log = Some(Instant::now());
                                        let qp_str = encoder
                                            .last_packet_qp
                                            .map_or_else(|| "n/a".into(), |q| format!("{q:.1}"));
                                        let kind = if job.damaged { "scene" } else { "refine" };
                                        eprintln!(
                                            "quality-pressure: source=0x{source_id:x} kind={kind} frame={}KB/{}KB_vbv qp={qp_str} bitrate={}k fps={fps} refine={next_refine}",
                                            encoder.last_packet_bytes / 1024,
                                            vbv_bytes / 1024,
                                            encoder.bitrate,
                                        );
                                    }
                                }
                                let mut subs = shared_enc.subscribers.lock().unwrap();
                                let packet_count = packets.len();
                                for (idx, (is_key, data)) in packets.into_iter().enumerate() {
                                    let last_pkt = idx + 1 == packet_count;
                                    let mut data_opt = Some(data);
                                    let live_subs = subs.len();
                                    let mut sub_idx = 0usize;
                                    subs.retain(|sub| {
                                        sub_idx += 1;
                                        if sub.tx.is_closed() {
                                            return false;
                                        }
                                        let seq =
                                            sub.sequence.fetch_add(1, Ordering::Relaxed) + 1;
                                        let payload = if sub_idx == live_subs && last_pkt {
                                            data_opt.take().unwrap()
                                        } else {
                                            data_opt.as_ref().unwrap().clone()
                                        };
                                        let frame = MediaFrame {
                                            channel: source_channel,
                                            sequence: seq,
                                            key: is_key,
                                            data: payload,
                                        };
                                        if sub
                                            .tx
                                            .try_send(Output::Frame(
                                                frame,
                                                job.capture_start,
                                                enqueued,
                                            ))
                                            .is_err()
                                        {
                                            shared_enc.keyframe.store(true, Ordering::Release);
                                            dropped = true;
                                        }
                                        true
                                    });
                                }
                                drop(subs);

                                let mut m = shared_enc.metrics.lock().unwrap();
                                m.encode_time.record(total_encode);
                                m.color_convert = encoder.color_convert.clone();
                                m.hw_upload = encoder.hw_upload.clone();
                                m.hw_import = encoder.hw_import.clone();
                                m.submit = encoder.submit.clone();
                                m.receive = encoder.receive.clone();
                                m.frame_bytes = encoder.frame_bytes.clone();
                                m.encoded_qp = encoder.encoded_qp.clone();
                                m.keyframes = encoder.keyframes;
                                m.vbv_kbytes = vbv_bytes / 1024;
                                if dropped {
                                    m.producer_drops += 1;
                                }
                            }
                        })
                        .map_err(|e| TrackSpawnErrInfo::Fatal(format!("{e:#}")))?;

                    Ok((shared, preparer, capture, encode_tx, encode_thread))
                })();

                let (shared_cap, mut preparer, mut capture, encode_tx, encode_thread) =
                    match open_res {
                        Ok(tuple) => {
                            let _ = init_tx.send(Ok(tuple.0.clone()));
                            tuple
                        }
                        Err(e) => {
                            let _ = init_tx.send(Err(e));
                            return;
                        }
                    };
                // Wait until the spawning caller has installed our JoinHandle in `capture_thread`.
                let _ = thread_slot_rx.recv();

                let idle_skip_enabled =
                    std::env::var("IROH_VIEW_IDLE_SKIP").as_deref() != Ok("0");
                let trace_enabled = std::env::var_os("IROH_VIEW_TRACE").is_some();
                capture.reset_cursor();
                if let Some(cur_shape) = capture.current_cursor_shape() {
                    *shared_cap.latest_cursor_shape.lock().unwrap() = Some(cur_shape);
                }
                let period = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
                let mut next_frame = Instant::now();
                let mut last_captured_at = Instant::now() - Duration::from_secs(10);
                let mut capture_failures: u32 = 0;
                let mut encode_tx_opt = Some(encode_tx);
                let mut encode_handle = Some(encode_thread);
                let hub_cap = hub;

                let notify_subscribers = |subs: &Mutex<Vec<TrackSubscriber>>, ev: SharedTrackEvent| {
                    let guard = subs.lock().unwrap();
                    for sub in guard.iter() {
                        let _ = sub.status_tx.try_send(ev.clone());
                    }
                };

                let fatal_err: Option<String> = (|| -> Option<String> {
                    while !shared_cap.stop.load(Ordering::Acquire) {
                        if let Some(err) = shared_cap.metrics.lock().unwrap().error.take() {
                            return Some(format!("encode {source_id}: {err}"));
                        }
                        let damage = capture.take_damage().unwrap_or(DamagePoll {
                            dirty: true,
                            settling: false,
                        });
                        let warmup = shared_cap.warmup_frames.load(Ordering::Acquire);
                        let refine_rem = shared_cap.refine_remaining.load(Ordering::Acquire);
                        let should_cap = should_capture_frame(
                            idle_skip_enabled,
                            warmup,
                            shared_cap.keyframe.load(Ordering::Acquire),
                            refine_rem,
                            damage.dirty,
                            damage.settling,
                            last_captured_at.elapsed(),
                        );
                        if should_cap {
                            if !damage.dirty && refine_rem > 0 {
                                let mut cur = shared_cap.refine_remaining.load(Ordering::Acquire);
                                while cur > 0 {
                                    match shared_cap.refine_remaining.compare_exchange_weak(
                                        cur,
                                        cur - 1,
                                        Ordering::AcqRel,
                                        Ordering::Acquire,
                                    ) {
                                        Ok(_) => break,
                                        Err(actual) => cur = actual,
                                    }
                                }
                                shared_cap.metrics.lock().unwrap().refine_frames += 1;
                            }
                            let previous_capture = capture.name();
                            let capture_start = Instant::now();
                            match capture.frame() {
                                Ok((captured, kms_paused_transition)) => {
                                    if warmup > 0 {
                                        let mut cur =
                                            shared_cap.warmup_frames.load(Ordering::Acquire);
                                        while cur > 0 {
                                            match shared_cap.warmup_frames.compare_exchange_weak(
                                                cur,
                                                cur - 1,
                                                Ordering::AcqRel,
                                                Ordering::Acquire,
                                            ) {
                                                Ok(_) => break,
                                                Err(actual) => cur = actual,
                                            }
                                        }
                                    }
                                    last_captured_at = capture_start;
                                    if let Some(paused) = kms_paused_transition {
                                        notify_subscribers(
                                            &shared_cap.subscribers,
                                            SharedTrackEvent::MirrorGuardPaused(paused),
                                        );
                                    } else if capture_failures >= 3 {
                                        notify_subscribers(
                                            &shared_cap.subscribers,
                                            SharedTrackEvent::CaptureRecovered,
                                        );
                                    }
                                    capture_failures = 0;
                                    shared_cap
                                        .metrics
                                        .lock()
                                        .unwrap()
                                        .capture_time
                                        .record(capture_start.elapsed());

                                    let prep_start = Instant::now();
                                    let prepared = match captured {
                                        #[cfg(unix)]
                                        CapturedFrame::Gpu(gpu) => {
                                            match preparer.prepare_gpu(gpu) {
                                                Ok(p) => p,
                                                Err(e) => {
                                                    capture.disable_gpu(&e);
                                                    match capture.frame() {
                                                        Ok((CapturedFrame::Cpu(cpu), _)) => {
                                                            match preparer.prepare_cpu(cpu) {
                                                                Ok(p) => p,
                                                                Err(e) => return Some(format!("{e:#}")),
                                                            }
                                                        }
                                                        Ok((CapturedFrame::Gpu(g), _)) => {
                                                            match preparer.prepare_gpu(g) {
                                                                Ok(p) => p,
                                                                Err(e) => return Some(format!("{e:#}")),
                                                            }
                                                        }
                                                        Err(e) => return Some(format!("{e:#}")),
                                                    }
                                                }
                                            }
                                        }
                                        CapturedFrame::Cpu(cpu) => {
                                            match preparer.prepare_cpu(cpu) {
                                                Ok(p) => p,
                                                Err(e) => return Some(format!("{e:#}")),
                                            }
                                        }
                                    };
                                    let prepare_elapsed = prep_start.elapsed();
                                    if previous_capture != capture.name() {
                                        let new_name = capture.name().to_owned();
                                        *shared_cap.capture_name.lock().unwrap() = new_name.clone();
                                        notify_subscribers(
                                            &shared_cap.subscribers,
                                            SharedTrackEvent::CaptureBackendChanged {
                                                source_id,
                                                capture: new_name,
                                            },
                                        );
                                    }
                                    if let Some(tx_enc) = &encode_tx_opt
                                        && tx_enc
                                            .send(EncodeJob {
                                                prepared,
                                                capture_start,
                                                prepare_elapsed,
                                                damaged: damage.dirty,
                                            })
                                            .is_err()
                                    {
                                        let err = shared_cap
                                            .metrics
                                            .lock()
                                            .unwrap()
                                            .error
                                            .take()
                                            .unwrap_or_else(|| "encode worker exited".into());
                                        return Some(format!("encode {source_id}: {err}"));
                                    }
                                }
                                Err(e) => {
                                    capture_failures += 1;
                                    if !is_locked {
                                        if capture_failures >= fps.max(10) {
                                            return Some(format!(
                                                "capture {} failed repeatedly: {e:#}",
                                                shared_cap.source.title
                                            ));
                                        }
                                        if capture_failures == 3 {
                                            notify_subscribers(
                                                &shared_cap.subscribers,
                                                SharedTrackEvent::CaptureRetrying {
                                                    detail: format!(
                                                        "{}: {e:#}",
                                                        shared_cap.source.title
                                                    ),
                                                },
                                            );
                                        }
                                    } else {
                                        std::thread::sleep(Duration::from_millis(50));
                                    }
                                    if trace_enabled {
                                        eprintln!("capture {source_id}: {e:#}");
                                    }
                                }
                            }
                        } else {
                            shared_cap.metrics.lock().unwrap().idle_skipped += 1;
                        }

                        // Forward embedded cursor updates (Wayland PipeWire / Windows DXGI) to subscribers.
                        if let Some(poll) = capture.poll_cursor(&shared_cap.source) {
                            if let Some(ref shape) = poll.shape {
                                *shared_cap.latest_cursor_shape.lock().unwrap() =
                                    Some(shape.clone());
                            }
                            let subs = shared_cap.subscribers.lock().unwrap();
                            for sub in subs.iter() {
                                if !sub.send_cursor {
                                    continue;
                                }
                                if let Some(ref shape) = poll.shape {
                                    let _ = sub.tx.try_send(Output::Control(
                                        ServerMessage::CursorShape {
                                            width: shape.width,
                                            height: shape.height,
                                            xhot: shape.xhot,
                                            yhot: shape.yhot,
                                            rgba: shape.rgba.clone(),
                                        },
                                    ));
                                }
                                if let Some((x, y, visible)) = poll.pos {
                                    let _ = sub.tx.try_send(Output::Control(
                                        ServerMessage::CursorPos { x, y, visible },
                                    ));
                                }
                            }
                        }

                        next_frame += period;
                        let now = Instant::now();
                        if next_frame + period < now {
                            next_frame = now;
                        } else if next_frame > now {
                            // Wake promptly if a new subscriber joins or stop is signaled.
                            let step = Duration::from_millis(16);
                            while !shared_cap.stop.load(Ordering::Acquire) {
                                if shared_cap.keyframe.load(Ordering::Acquire) {
                                    break;
                                }
                                let cur = Instant::now();
                                if cur >= next_frame {
                                    break;
                                }
                                let rem = next_frame - cur;
                                if rem <= step {
                                    sleep_until_precise(next_frame);
                                    break;
                                }
                                sleep_until_precise(cur + step);
                            }
                        }
                    }
                    None
                })();

                // Always unwind encode thread BEFORE dropping preparer & capture so all GPU leases
                // and hardware surfaces release in strict order.
                drop(encode_tx_opt.take());
                if let Some(h) = encode_handle.take() {
                    let _ = h.join();
                }
                drop(preparer);
                drop(capture);

                if let Some(error) = fatal_err {
                    {
                        let subs = shared_cap.subscribers.lock().unwrap();
                        shared_cap.alive.store(false, Ordering::Release);
                        for sub in subs.iter() {
                            let _ = sub.status_tx.try_send(SharedTrackEvent::FatalError {
                                source_id,
                                error: error.clone(),
                            });
                        }
                    }
                    let cur_key = shared_cap.key.lock().unwrap().clone();
                    hub_cap.remove_if_same(&cur_key, &shared_cap);
                }
            })
            .map_err(|e| TrackSpawnErrInfo::Fatal(format!("{e:#}")))?;

        match init_rx.recv() {
            Ok(Ok(shared)) => {
                *shared.capture_thread.lock().unwrap() = Some(cap_thread);
                let _ = thread_slot_tx.send(shared.clone());
                Ok(shared)
            }
            Ok(Err(e)) => {
                let _ = cap_thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = cap_thread.join();
                Err(TrackSpawnErrInfo::Fatal(
                    "capture thread exited during initialization".into(),
                ))
            }
        }
    }
}

struct HostTrackHub {
    tracks: SingleFlightMap<EncodeKey, SharedTrack, TrackSpawnErrInfo>,
}

impl HostTrackHub {
    fn new() -> Self {
        Self {
            tracks: SingleFlightMap::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn subscribe(
        self: &Arc<Self>,
        key: EncodeKey,
        source: Source,
        bitrate: u32,
        viewer: ViewerId,
        sequence: Arc<AtomicU64>,
        tx: mpsc::Sender<Output>,
        status_tx: std::sync::mpsc::SyncSender<SharedTrackEvent>,
        send_cursor: bool,
    ) -> std::result::Result<(TrackLease, bool), TrackSpawnError> {
        let mut pending_sub = Some(TrackSubscriber {
            viewer,
            sequence,
            tx,
            status_tx,
            send_cursor,
        });
        loop {
            let hub_clone = self.clone();
            let key_for_init = key.clone();
            let source_for_init = source.clone();
            let (track, created) = self
                .tracks
                .get_or_try_init(
                    key.clone(),
                    |t| t.is_alive(),
                    || {
                        let sub = pending_sub.take().unwrap();
                        SharedTrack::spawn(hub_clone, key_for_init, source_for_init, bitrate, sub)
                    },
                )
                .map_err(TrackSpawnError::from)?;

            if !created && let Some(sub) = pending_sub.take() {
                if let Err(returned_sub) = track.try_add_subscriber(sub) {
                    // The existing track entered teardown between `get_or_try_init` and
                    // `try_add_subscriber`; retry to spawn a fresh live track cleanly.
                    pending_sub = Some(returned_sub);
                    continue;
                }
            }
            return Ok((
                TrackLease {
                    viewer,
                    hub: self.clone(),
                    track,
                },
                created,
            ));
        }
    }

    fn remove_if_same(&self, key: &EncodeKey, track: &Arc<SharedTrack>) {
        self.tracks.remove_if_same(key, track);
    }

    fn rekey_if_vacant(
        &self,
        old_key: &EncodeKey,
        new_key: EncodeKey,
        track: &Arc<SharedTrack>,
    ) -> bool {
        self.tracks.rekey_if_vacant(old_key, new_key, track)
    }
}

struct TrackLease {
    viewer: ViewerId,
    hub: Arc<HostTrackHub>,
    track: Arc<SharedTrack>,
}

impl TrackLease {
    fn key(&self) -> EncodeKey {
        self.track.key.lock().unwrap().clone()
    }

    fn request_keyframe(&self) {
        self.track.request_keyframe();
    }

    /// Fast path for a solo subscriber on an encoder supporting live bitrate updates: updates
    /// bitrate in-place (re-keying atomically if the bucket moved and the new bucket is vacant).
    /// Returns `false` if other viewers share this track OR another track already exists at
    /// `new_key` (allowing the caller to split cleanly or auto-reconverge!).
    fn try_update_bitrate_in_place(&self, new_bitrate: u32, new_key: &EncodeKey) -> bool {
        if !self.track.supports_live_bitrate {
            return false;
        }
        // Hold `subscribers` across the solo check + rekey so a concurrent viewer cannot attach
        // and silently inherit a degraded bitrate meant only for this solo subscriber.
        let subs = self.track.subscribers.lock().unwrap();
        if !self.track.alive.load(Ordering::Acquire)
            || subs.len() != 1
            || subs[0].viewer != self.viewer
        {
            return false;
        }
        let mut key_guard = self.track.key.lock().unwrap();
        if *key_guard == *new_key {
            self.track
                .target_bitrate
                .store(new_bitrate, Ordering::Release);
            return true;
        }
        if !key_guard.differs_only_in_bitrate(new_key) {
            return false;
        }
        if self
            .hub
            .rekey_if_vacant(&key_guard, new_key.clone(), &self.track)
        {
            *key_guard = new_key.clone();
            self.track
                .target_bitrate
                .store(new_bitrate, Ordering::Release);
            true
        } else {
            // Another shared track already exists at `new_key`: let caller drop this solo lease
            // and re-converge onto the shared encoder.
            false
        }
    }
}

impl Drop for TrackLease {
    fn drop(&mut self) {
        if self
            .track
            .remove_subscriber_and_mark_dead_if_empty(self.viewer)
        {
            let cur_key = self.track.key.lock().unwrap().clone();
            self.hub.remove_if_same(&cur_key, &self.track);
            self.track.stop_and_join();
        }
    }
}

enum InputCommand {
    Sources(Vec<Source>),
    Status(StreamStatus),
    Event(Input),
}

enum CaptureCommand {
    Keyframe(u64),
    Action(HostAction),
    Select(Selection),
    SetPaused(bool),
    Reconfigure {
        bitrate: u32,
        quality: EncodeQuality,
        intra_refresh: bool,
    },
}

enum WatchCommand {
    Refresh,
    Action(HostAction),
    Select(Selection),
}

fn apply_host_action(display: &HostSession, selection: &Selection, action: &HostAction) {
    let result = match action {
        HostAction::WakeDisplay => display.wake_display(),
        HostAction::RestoreWindow { id, maximize } => {
            if !display.is_screen_locked()
                && matches!(selection, Selection::Window(sel_id) if sel_id == id)
            {
                display.restore_window(*id, *maximize)
            } else {
                Ok(())
            }
        }
        HostAction::RestoreApp { app, maximize } => {
            if !display.is_screen_locked()
                && matches!(selection, Selection::App(sel_app) if sel_app.eq_ignore_ascii_case(app))
            {
                display.restore_app(app, *maximize).map(|_| ())
            } else {
                Ok(())
            }
        }
        HostAction::RefreshSources => Ok(()),
    };
    if let Err(e) = result {
        eprintln!("host action {action:?} failed: {e:#}");
    }
}

#[derive(Default)]
struct LiveHostLoad {
    encode_p95_ms: f64,
    qp_p95: f64,
    frame_kb_p95: f64,
    producer_drops: u64,
    supports_intra_refresh: bool,
    supports_live_bitrate: bool,
    initial_tier: Option<EncodeQuality>,
    effective_fps: u32,
    max_bitrate_ceiling: u32,
}

fn input(
    viewer_id: ViewerId,
    hub: Arc<HostHub>,
    commands: std::sync::mpsc::Receiver<InputCommand>,
    tx: mpsc::Sender<Output>,
    stop: Arc<AtomicBool>,
    isolated: bool,
    prefer_uinput: bool,
    allow_gamepad: bool,
) -> Result<()> {
    let mut sink = HostInputSink::open(isolated, prefer_uinput)?;
    let mut gamepads = crate::gamepad::HostGamepadManager::default();
    let mut sources: Vec<Source> = Vec::new();
    hub.input.register(viewer_id);

    struct InputUnregister<'a> {
        viewer_id: ViewerId,
        hub: &'a HostHub,
        sink: &'a mut HostInputSink,
        sources: &'a [Source],
    }
    impl Drop for InputUnregister<'_> {
        fn drop(&mut self) {
            for ev in self.hub.input.unregister(self.viewer_id) {
                self.sink.apply(&ev, self.sources);
            }
        }
    }

    while !stop.load(Ordering::Relaxed) {
        let timeout = if gamepads.has_active() {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(100)
        };
        match commands.recv_timeout(timeout) {
            Ok(InputCommand::Sources(selected)) => {
                if sources
                    .iter()
                    .any(|old| !selected.iter().any(|new| new.id == old.id))
                {
                    for ev in hub.input.filter(viewer_id, Input::ReleaseAll) {
                        sink.apply(&ev, &sources);
                    }
                    let _ = gamepads.handle_input(&Input::ReleaseAll);
                }
                sources = selected;
                sink.on_sources_changed();
            }
            Ok(InputCommand::Status(status)) => sink.set_stream_status(&status),
            Ok(InputCommand::Event(event)) => match &event {
                Input::GamepadConnect { .. }
                | Input::GamepadState { .. }
                | Input::GamepadDisconnect { .. } => {
                    if allow_gamepad
                        && let Some((slot, strong, weak)) = gamepads.handle_input(&event)
                    {
                        let _ = tx.try_send(Output::Control(ServerMessage::GamepadRumble {
                            slot,
                            strong,
                            weak,
                        }));
                    }
                }
                Input::ReleaseAll => {
                    for ev in hub.input.filter(viewer_id, Input::ReleaseAll) {
                        sink.apply(&ev, &sources);
                    }
                    let _ = gamepads.handle_input(&event);
                }
                _ => {
                    for ev in hub.input.filter(viewer_id, event) {
                        sink.apply(&ev, &sources);
                    }
                }
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if allow_gamepad && gamepads.has_active() {
            for (slot, strong, weak) in gamepads.poll_rumble() {
                let _ = tx.try_send(Output::Control(ServerMessage::GamepadRumble {
                    slot,
                    strong,
                    weak,
                }));
            }
        }
    }
    let _cleanup = InputUnregister {
        viewer_id,
        hub: &hub,
        sink: &mut sink,
        sources: &sources,
    };
    Ok(())
}

fn sleep_until_precise(target: Instant) {
    let now = Instant::now();
    if target <= now {
        return;
    }
    let remaining = target - now;
    // Sleep coarsely until 1.2 ms before the deadline, then refine with brief yields
    // so Linux timer slack does not drag 60 fps pacing down to ~57 fps.
    let spin_margin = Duration::from_micros(1200);
    if remaining > spin_margin {
        std::thread::sleep(remaining - spin_margin);
    }
    while Instant::now() < target {
        std::hint::spin_loop();
    }
}

#[allow(clippy::too_many_arguments)]
fn capture(
    viewer_id: ViewerId,
    hub: Arc<HostHub>,
    request: StreamRequest,
    tx: mpsc::Sender<Output>,
    commands: std::sync::mpsc::Receiver<CaptureCommand>,
    stop: Arc<AtomicBool>,
    input: Option<std::sync::mpsc::SyncSender<InputCommand>>,
    load: Arc<Mutex<LiveHostLoad>>,
    cursor_capable: bool,
) -> Result<()> {
    let initial_display = HostSession::open()?;
    let is_wayland = initial_display.is_wayland();
    let (initial_all, initial_selected, initial_status) =
        initial_display.resolve_selection(&request.selection)?;
    let mut initial_monitors: Vec<Source> = initial_all
        .iter()
        .filter(|s| s.kind == "screen")
        .cloned()
        .collect();
    initial_monitors.sort_by(|a, b| (a.x, a.y, &a.title).cmp(&(b.x, b.y, &b.title)));
    let initial_apps = extract_open_apps(&initial_all);
    ensure!(
        !initial_selected.is_empty()
            || matches!(request.selection, Selection::App(_))
            || matches!(
                initial_status,
                StreamStatus::WindowMinimized { .. }
                    | StreamStatus::ScreenLocked { .. }
                    | StreamStatus::DisplayAsleep
            ),
        "selected window or monitor does not exist"
    );
    drop(initial_display);

    // Poll window/monitor metadata and status on a background thread so round-trips
    // never stall the 60 fps video capture loop.
    type SourceWatchUpdate = (
        Vec<Source>,
        StreamStatus,
        Option<Vec<Source>>,
        Option<Vec<String>>,
    );
    let (source_tx, source_rx) =
        std::sync::mpsc::sync_channel::<Result<SourceWatchUpdate>>(4);
    let (refresh_tx, refresh_rx) = std::sync::mpsc::sync_channel::<WatchCommand>(8);
    let mut watch_selection = request.selection.clone();
    let watch_stop = stop.clone();
    let watch_initial = initial_selected.clone();
    let watch_initial_status = initial_status.clone();
    let watch_initial_monitors = initial_monitors.clone();
    let watch_initial_apps = initial_apps.clone();
    std::thread::Builder::new()
        .name("source-watch".into())
        .spawn(move || {
            let Ok(display) = HostSession::open() else {
                return;
            };
            let mut last = watch_initial;
            let mut last_status = watch_initial_status;
            let mut last_monitors = watch_initial_monitors;
            let mut last_apps = watch_initial_apps;
            while !watch_stop.load(Ordering::Relaxed) {
                match refresh_rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(WatchCommand::Action(action)) => {
                        apply_host_action(&display, &watch_selection, &action);
                        std::thread::sleep(Duration::from_millis(30));
                    }
                    Ok(WatchCommand::Select(next_selection)) => {
                        watch_selection = next_selection;
                    }
                    Ok(WatchCommand::Refresh)
                    | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
                if watch_stop.load(Ordering::Relaxed) {
                    break;
                }
                match display.resolve_selection(&watch_selection) {
                    Ok((all_sources, selected, status)) => {
                        let mut monitors: Vec<Source> = all_sources
                            .iter()
                            .filter(|s| s.kind == "screen")
                            .cloned()
                            .collect();
                        monitors.sort_by(|a, b| (a.x, a.y, &a.title).cmp(&(b.x, b.y, &b.title)));
                        let monitors_update = if monitors != last_monitors {
                            last_monitors = monitors.clone();
                            Some(monitors)
                        } else {
                            None
                        };
                        let apps = extract_open_apps(&all_sources);
                        let apps_update = if apps != last_apps {
                            last_apps = apps.clone();
                            Some(apps)
                        } else {
                            None
                        };
                        if selected != last
                            || status != last_status
                            || monitors_update.is_some()
                            || apps_update.is_some()
                        {
                            last = selected.clone();
                            last_status = status.clone();
                            if source_tx
                                .send(Ok((selected, status, monitors_update, apps_update)))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = source_tx.send(Err(e));
                        break;
                    }
                }
            }
        })?;

    let mut tracks: HashMap<u64, TrackLease> = HashMap::new();
    let mut sequences: HashMap<u64, Arc<AtomicU64>> = HashMap::new();
    let (track_event_tx, track_event_rx) =
        std::sync::mpsc::sync_channel::<SharedTrackEvent>(32);
    let mut sources: Vec<Source> = Vec::new();
    let mut initialized = false;
    let mut selection_status = initial_status.clone();
    let mut reported_status: Option<StreamStatus> = None;
    let mut pending_update: Option<SourceWatchUpdate> = Some((
        initial_selected,
        initial_status,
        Some(initial_monitors),
        Some(initial_apps),
    ));
    let auto_quality = EncodeQuality::is_auto(&request.quality);
    let adapt_bitrate = request.qp.is_none() && (request.adaptive_bitrate || auto_quality);
    let auto_bitrate = request.auto_bitrate && adapt_bitrate;
    let initial_host_hz = pending_update
        .as_ref()
        .and_then(|(s, _, _, _)| s.iter().filter_map(|src| src.refresh_hz).max());
    let mut effective_fps = negotiate_fps(request.fps, request.auto_fps, initial_host_hz);
    let compute_ceiling = |srcs: &[Source], fps: u32| -> u32 {
        if !auto_bitrate {
            return request.bitrate;
        }
        srcs.iter()
            .map(|s| {
                crate::rate::resolution_bitrate_ceiling(s.width, s.height, fps, request.yuv444)
            })
            .max()
            .unwrap_or(request.bitrate)
    };
    let initial_ceiling = pending_update
        .as_ref()
        .map(|(s, _, _, _)| compute_ceiling(s, effective_fps))
        .unwrap_or(request.bitrate);
    let mut bitrate = if auto_bitrate {
        request.bitrate.min(initial_ceiling)
    } else {
        request.bitrate
    };
    let mut current_quality = if auto_quality {
        pending_update
            .as_ref()
            .and_then(|(s, _, _, _)| s.first())
            .map(|s| {
                crate::rate::initial_auto_tier(s.width, s.height, effective_fps, &request.encoder)
            })
            .unwrap_or(EncodeQuality::Balanced)
    } else {
        EncodeQuality::parse(&request.quality)
    };
    let mut current_intra_refresh = request.intra_refresh;
    {
        let mut s = load.lock().unwrap();
        s.initial_tier = Some(current_quality);
        s.effective_fps = effective_fps;
        s.max_bitrate_ceiling = initial_ceiling;
    }
    let mirror_guard = crate::mirror_guard::is_enabled(request.mirror_guard);
    let mut measured = Instant::now();
    let mut load_measured = Instant::now();
    let mut cumulative_producer_drops = 0u64;
    let mut cursor = if is_wayland {
        None
    } else {
        crate::cursor::CursorTracker::open().ok()
    };
    let mut pending_cursor_shape: Option<ServerMessage> = None;
    let mut video_paused = false;
    let mut pending_command: Option<CaptureCommand> = None;
    let mut last_logged_fps: Option<u32> = None;
    let mut next_spawn_retry: Option<Instant> = None;

    let make_encode_key = |source: &Source,
                           fps: u32,
                           br: u32,
                           quality: EncodeQuality,
                           intra_refresh: bool,
                           is_locked: bool|
     -> EncodeKey {
        EncodeKey {
            source_id: source.id,
            width: source.width,
            height: source.height,
            fps,
            bitrate_bucket_kbps: bitrate_bucket_kbps(br, request.qp),
            encoder_choice: request.encoder.clone(),
            capture_choice: request.capture.clone(),
            qp: request.qp,
            bit10: request.bit10 || request.hdr,
            hdr: request.hdr,
            yuv444: request.yuv444,
            intra_refresh,
            quality,
            mirror_guard,
            cursor_metadata: cursor_capable,
            is_locked,
        }
    };

    while !stop.load(Ordering::Relaxed) {
        while let Ok(update) = source_rx.try_recv() {
            let (sel, st, mon, apps) = update?;
            let prev = pending_update.take();
            let merged_mon = mon.or_else(|| prev.as_ref().and_then(|(_, _, m, _)| m.clone()));
            let merged_apps = apps.or_else(|| prev.and_then(|(_, _, _, a)| a));
            pending_update = Some((sel, st, merged_mon, merged_apps));
        }
        while let Ok(ev) = track_event_rx.try_recv() {
            match ev {
                SharedTrackEvent::CaptureBackendChanged { source_id, capture } => {
                    if let Some(lease) = tracks.get(&source_id) {
                        tx.blocking_send(Output::Control(ServerMessage::Encoder {
                            source: source_id,
                            name: lease.track.encoder_name.clone(),
                            capture,
                            qp: lease.track.qp,
                            adaptive_bitrate: adapt_bitrate,
                            fec: request.fec,
                        }))?;
                    }
                }
                SharedTrackEvent::CaptureRetrying { detail } => {
                    let status = StreamStatus::CaptureRetrying { detail };
                    if reported_status.as_ref() != Some(&status) {
                        reported_status = Some(status.clone());
                        let _ = tx.try_send(Output::Control(ServerMessage::Status(status)));
                    }
                    let _ = refresh_tx.try_send(WatchCommand::Refresh);
                }
                SharedTrackEvent::CaptureRecovered => {
                    if reported_status.as_ref() != Some(&selection_status) {
                        reported_status = Some(selection_status.clone());
                        let _ = tx.try_send(Output::Control(ServerMessage::Status(
                            selection_status.clone(),
                        )));
                    }
                }
                SharedTrackEvent::MirrorGuardPaused(paused) => {
                    let status = if paused {
                        StreamStatus::MirrorGuardPaused
                    } else {
                        selection_status.clone()
                    };
                    if reported_status.as_ref() != Some(&status) {
                        reported_status = Some(status.clone());
                        let _ = tx.try_send(Output::Control(ServerMessage::Status(status)));
                    }
                }
                SharedTrackEvent::FatalError { source_id, error } => {
                    if tracks.remove(&source_id).is_some() {
                        anyhow::bail!("{error}");
                    }
                }
            }
        }
        let retry_missing_tracks = !video_paused
            && pending_update.is_none()
            && next_spawn_retry.is_some_and(|at| Instant::now() >= at)
            && sources.iter().any(|s| !tracks.contains_key(&s.id));
        if retry_missing_tracks {
            pending_update = Some((sources.clone(), selection_status.clone(), None, None));
        }
        if let Some((selected, next_status, monitors_update, apps_update)) = pending_update.take() {
            if let Some(monitors) = monitors_update {
                tx.blocking_send(Output::Control(ServerMessage::Monitors(monitors)))?;
            }
            if let Some(apps) = apps_update {
                tx.blocking_send(Output::Control(ServerMessage::Apps(apps)))?;
            }
            let host_hz = selected.iter().filter_map(|s| s.refresh_hz).max();
            let next_fps = negotiate_fps(request.fps, request.auto_fps, host_hz);
            let fps_changed = next_fps != effective_fps;
            if fps_changed {
                effective_fps = next_fps;
                load.lock().unwrap().effective_fps = effective_fps;
            }
            if request.auto_fps && last_logged_fps != Some(effective_fps) && !selected.is_empty() {
                last_logged_fps = Some(effective_fps);
                match host_hz {
                    Some(hz) => eprintln!(
                        "Auto FPS: {effective_fps} fps (viewer={} Hz, host={hz} Hz)",
                        request.fps
                    ),
                    None => eprintln!(
                        "Auto FPS: {effective_fps} fps (viewer={} Hz, host refresh unknown)",
                        request.fps
                    ),
                }
            }
            let is_locked = matches!(next_status, StreamStatus::ScreenLocked { .. });
            let sources_changed = !initialized || selected != sources || fps_changed;
            let need_spawn = !video_paused
                && (sources_changed
                    || retry_missing_tracks
                    || selected.iter().any(|s| !tracks.contains_key(&s.id)));
            selection_status = next_status;
            // Deliver lock/asleep status to InputSink BEFORE switching sources so no input event
            // ever hits a lock-screen source while `screen_locked == false`.
            if is_locked && reported_status.as_ref() != Some(&selection_status) {
                reported_status = Some(selection_status.clone());
                if let Some(input) = &input {
                    let _ = input.send(InputCommand::Status(selection_status.clone()));
                }
                tx.blocking_send(Output::Control(ServerMessage::Status(
                    selection_status.clone(),
                )))?;
            }
            let mut transient_spawn_detail: Option<String> = None;
            if sources_changed && !need_spawn {
                initialized = true;
                if let Some(input) = &input {
                    input.send(InputCommand::Sources(selected.clone()))?;
                }
                tx.blocking_send(Output::Control(ServerMessage::Sources(selected.clone())))?;
                sources = selected;
            } else if need_spawn {
                initialized = true;
                if sources_changed {
                    if let Some(input) = &input {
                        input.send(InputCommand::Sources(selected.clone()))?;
                    }
                    tx.blocking_send(Output::Control(ServerMessage::Sources(selected.clone())))?;
                }
                let ids: HashSet<_> = selected.iter().map(|s| s.id).collect();
                tracks.retain(|id, lease| {
                    if ids.contains(id) {
                        true
                    } else {
                        cumulative_producer_drops = cumulative_producer_drops
                            .saturating_add(lease.track.metrics.lock().unwrap().producer_drops);
                        false
                    }
                });
                let mut selected = selected;
                let mut dims_adjusted = false;
                for source in &mut selected {
                    let desired_key = make_encode_key(
                        source,
                        effective_fps,
                        bitrate,
                        current_quality,
                        current_intra_refresh,
                        is_locked,
                    );
                    let need_replace = tracks.get(&source.id).is_some_and(|lease| {
                        let cur = lease.key();
                        !lease.track.is_alive()
                            || (cur != desired_key
                                && !(cur.differs_only_in_bitrate(&desired_key)
                                    && lease.track.subscriber_count() == 1
                                    && lease.track.supports_live_bitrate))
                            || (lease.track.source.kind != "window"
                                && (lease.track.source.x != source.x
                                    || lease.track.source.y != source.y))
                    });
                    if need_replace && let Some(removed) = tracks.remove(&source.id) {
                        cumulative_producer_drops = cumulative_producer_drops
                            .saturating_add(removed.track.metrics.lock().unwrap().producer_drops);
                    }
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        tracks.entry(source.id)
                    {
                        let seq = sequences.entry(source.id).or_default().clone();
                        let send_cursor = cursor.is_none() && cursor_capable;
                        let (lease, created) = match hub.tracks.subscribe(
                            desired_key,
                            source.clone(),
                            bitrate,
                            viewer_id,
                            seq,
                            tx.clone(),
                            track_event_tx.clone(),
                            send_cursor,
                        ) {
                            Ok(pair) => pair,
                            Err(TrackSpawnError::Fatal(e)) => return Err(e),
                            Err(TrackSpawnError::Transient(e)) => {
                                eprintln!(
                                    "Transient capture open failure for {} 0x{:x} ({:?}): {e:#}",
                                    source.kind, source.id, source.title
                                );
                                transient_spawn_detail = Some(format!("{}: {e:#}", source.title));
                                let _ = refresh_tx.try_send(WatchCommand::Refresh);
                                continue;
                            }
                        };
                        if lease.track.source.width != source.width
                            || lease.track.source.height != source.height
                        {
                            source.width = lease.track.source.width;
                            source.height = lease.track.source.height;
                            dims_adjusted = true;
                        }
                        let capture_name = lease.track.capture_name();
                        let mode_tag = if created { "new" } else { "shared" };
                        eprintln!(
                            "Source ready ({mode_tag}): {} 0x{:x} {:?}, {}x{}@{}fps; encoder={}; capture={}; quality={}",
                            source.kind,
                            source.id,
                            source.title,
                            source.width & !1,
                            source.height & !1,
                            effective_fps,
                            lease.track.encoder_name,
                            capture_name,
                            current_quality.as_str()
                        );
                        tx.blocking_send(Output::Control(ServerMessage::Encoder {
                            source: source.id,
                            name: lease.track.encoder_name.clone(),
                            capture: capture_name,
                            qp: lease.track.qp,
                            adaptive_bitrate: adapt_bitrate,
                            fec: request.fec,
                        }))?;
                        entry.insert(lease);
                    }
                }
                if dims_adjusted {
                    if let Some(input) = &input {
                        input.send(InputCommand::Sources(selected.clone()))?;
                    }
                    tx.blocking_send(Output::Control(ServerMessage::Sources(selected.clone())))?;
                }
                sources = selected;
                next_spawn_retry = if transient_spawn_detail.is_some() {
                    Some(Instant::now() + Duration::from_millis(500))
                } else {
                    None
                };
                {
                    let mut s = load.lock().unwrap();
                    s.max_bitrate_ceiling = compute_ceiling(&sources, effective_fps);
                    s.supports_live_bitrate = !tracks.is_empty()
                        && tracks.values().all(|t| t.track.supports_live_bitrate);
                }
                if let Some(c) = &mut cursor {
                    c.reset();
                }
            }
            let effective_status = if let Some(detail) = transient_spawn_detail
                && tracks.is_empty()
                && matches!(selection_status, StreamStatus::Active)
            {
                StreamStatus::CaptureRetrying { detail }
            } else {
                selection_status.clone()
            };
            if reported_status.as_ref() != Some(&effective_status) {
                reported_status = Some(effective_status.clone());
                if let Some(input) = &input {
                    let _ = input.send(InputCommand::Status(effective_status.clone()));
                }
                tx.blocking_send(Output::Control(ServerMessage::Status(effective_status)))?;
            }
        }
        while let Some(command) = pending_command.take().or_else(|| commands.try_recv().ok()) {
            match command {
                CaptureCommand::Keyframe(id) => {
                    if let Some(lease) = tracks.get(&id) {
                        lease.request_keyframe();
                    }
                }
                CaptureCommand::Action(action) => {
                    if matches!(action, HostAction::RefreshSources) {
                        for lease in tracks.values() {
                            lease.request_keyframe();
                        }
                    }
                    let _ = refresh_tx.try_send(WatchCommand::Action(action));
                }
                CaptureCommand::Select(selection) => {
                    if let Some(input) = &input {
                        let _ = input.try_send(InputCommand::Event(Input::ReleaseAll));
                    }
                    let _ = refresh_tx.try_send(WatchCommand::Select(selection));
                }
                CaptureCommand::SetPaused(paused) => {
                    if video_paused != paused {
                        video_paused = paused;
                        if paused {
                            // Drop track leases while hidden so idle sources release immediately
                            // when no other viewer is watching them.
                            for lease in tracks.values() {
                                cumulative_producer_drops = cumulative_producer_drops
                                    .saturating_add(
                                        lease.track.metrics.lock().unwrap().producer_drops,
                                    );
                            }
                            tracks.clear();
                        } else {
                            pending_update = Some((
                                sources.clone(),
                                selection_status.clone(),
                                None,
                                None,
                            ));
                            let now = Instant::now();
                            measured = now;
                            load_measured = now;
                        }
                    }
                }
                CaptureCommand::Reconfigure {
                    bitrate: next_bitrate,
                    quality: next_quality,
                    intra_refresh: next_intra_refresh,
                } => {
                    let effective_bitrate = if adapt_bitrate { next_bitrate } else { bitrate };
                    let effective_quality = if auto_quality {
                        next_quality
                    } else {
                        current_quality
                    };
                    let effective_intra_refresh = if auto_quality {
                        next_intra_refresh
                    } else {
                        current_intra_refresh
                    };
                    let bitrate_changed = effective_bitrate != bitrate;
                    let quality_changed = effective_quality != current_quality;
                    let intra_refresh_changed = effective_intra_refresh != current_intra_refresh;
                    if !bitrate_changed && !quality_changed && !intra_refresh_changed {
                        continue;
                    }
                    bitrate = effective_bitrate;
                    current_quality = effective_quality;
                    current_intra_refresh = effective_intra_refresh;
                    if video_paused {
                        continue;
                    }
                    let is_locked = matches!(selection_status, StreamStatus::ScreenLocked { .. });
                    let active_ids: Vec<u64> = tracks.keys().copied().collect();
                    for source_id in active_ids {
                        let Some(source) = sources.iter().find(|s| s.id == source_id).cloned()
                        else {
                            continue;
                        };
                        let desired_key = make_encode_key(
                            &source,
                            effective_fps,
                            bitrate,
                            current_quality,
                            current_intra_refresh,
                            is_locked,
                        );
                        if !quality_changed
                            && !intra_refresh_changed
                            && tracks.get(&source_id).is_some_and(|lease| {
                                lease.try_update_bitrate_in_place(bitrate, &desired_key)
                            })
                        {
                            continue;
                        }
                        if let Some(old_lease) = tracks.remove(&source_id) {
                            cumulative_producer_drops = cumulative_producer_drops.saturating_add(
                                old_lease.track.metrics.lock().unwrap().producer_drops,
                            );
                        }
                        let seq = sequences.entry(source_id).or_default().clone();
                        let send_cursor = cursor.is_none() && cursor_capable;
                        let (lease, created) = match hub.tracks.subscribe(
                            desired_key,
                            source.clone(),
                            bitrate,
                            viewer_id,
                            seq,
                            tx.clone(),
                            track_event_tx.clone(),
                            send_cursor,
                        ) {
                            Ok(pair) => pair,
                            Err(TrackSpawnError::Fatal(e)) => return Err(e),
                            Err(TrackSpawnError::Transient(e)) => {
                                eprintln!(
                                    "Transient capture reopen failure during reconfigure for {} 0x{:x} ({:?}): {e:#}",
                                    source.kind, source.id, source.title
                                );
                                next_spawn_retry =
                                    Some(Instant::now() + Duration::from_millis(500));
                                let _ = refresh_tx.try_send(WatchCommand::Refresh);
                                continue;
                            }
                        };
                        let capture_name = lease.track.capture_name();
                        if !created {
                            eprintln!(
                                "Viewer {viewer_id:?}: re-converged onto shared encoder for {} 0x{:x} ({})",
                                source.kind, source.id, lease.track.encoder_name
                            );
                        }
                        tx.blocking_send(Output::Control(ServerMessage::Encoder {
                            source: source.id,
                            name: lease.track.encoder_name.clone(),
                            capture: capture_name,
                            qp: lease.track.qp,
                            adaptive_bitrate: adapt_bitrate,
                            fec: request.fec,
                        }))?;
                        tracks.insert(source.id, lease);
                    }
                }
            }
        }
        if video_paused {
            match commands.recv_timeout(Duration::from_millis(200)) {
                Ok(cmd) => pending_command = Some(cmd),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
            continue;
        }
        if let Some(c) = &mut cursor {
            if let Ok(update) = c.poll(&sources) {
                if let Some(shape) = update.shape {
                    pending_cursor_shape = Some(ServerMessage::CursorShape {
                        width: shape.width,
                        height: shape.height,
                        xhot: shape.xhot,
                        yhot: shape.yhot,
                        rgba: shape.rgba,
                    });
                }
                if let Some((x, y, visible)) = update.pos {
                    let _ = tx.try_send(Output::Control(ServerMessage::CursorPos {
                        x,
                        y,
                        visible,
                    }));
                }
            }
            if let Some(msg) = pending_cursor_shape.take()
                && let Err(mpsc::error::TrySendError::Full(Output::Control(unsent))) =
                    tx.try_send(Output::Control(msg))
            {
                pending_cursor_shape = Some(unsent);
            }
        }
        if (auto_quality || adapt_bitrate) && load_measured.elapsed() >= Duration::from_millis(500)
        {
            let window = (effective_fps as usize).max(15);
            let mut max_p95_ms = 0.0f64;
            let mut max_qp_p95 = 0.0f64;
            let mut max_kb_p95 = 0.0f64;
            let mut active_drops = 0u64;
            let mut supports_ir = false;
            let supports_live = !tracks.is_empty()
                && tracks.values().all(|t| t.track.supports_live_bitrate);
            for lease in tracks.values() {
                let m = lease.track.metrics.lock().unwrap();
                max_p95_ms = max_p95_ms.max(m.encode_time.recent_p95_ms(window));
                max_qp_p95 = max_qp_p95.max(m.encoded_qp.recent_p95(window));
                max_kb_p95 = max_kb_p95.max(m.frame_bytes.recent_p95(window) / 1024.0);
                active_drops = active_drops.saturating_add(m.producer_drops);
                if matches!(lease.track.encoder_name.as_str(), "h264_nvenc" | "hevc_nvenc") {
                    supports_ir = true;
                }
            }
            let mut snapshot = load.lock().unwrap();
            snapshot.encode_p95_ms = max_p95_ms;
            snapshot.qp_p95 = max_qp_p95;
            snapshot.frame_kb_p95 = max_kb_p95;
            snapshot.producer_drops = cumulative_producer_drops.saturating_add(active_drops);
            snapshot.supports_intra_refresh = supports_ir;
            snapshot.supports_live_bitrate = supports_live;
            snapshot.max_bitrate_ceiling = compute_ceiling(&sources, effective_fps);
            load_measured = Instant::now();
        }
        if request.profile && measured.elapsed() >= Duration::from_secs(1) {
            let metrics = tracks
                .iter()
                .map(|(id, lease)| {
                    let t = &lease.track;
                    let m = t.metrics.lock().unwrap();
                    crate::metrics::HostTiming {
                        source: *id,
                        congestion: String::new(),
                        fps: t.fps,
                        gpu_conversion: t.gpu_conversion,
                        qp: t.qp,
                        low_power: t.low_power,
                        bitrate_kbps: t.qp.is_none().then_some(t.bitrate()),
                        vbv_kbytes: m.vbv_kbytes,
                        quality: current_quality.as_str().into(),
                        fec: request.fec,
                        capture_backend: t.capture_name(),
                        keyframes: m.keyframes,
                        idle_skipped: m.idle_skipped,
                        refine_frames: m.refine_frames,
                        frame_bytes: m.frame_bytes.summary(),
                        encoded_qp: m.encoded_qp.summary(),
                        capture: m.capture_time.summary(),
                        encode: m.encode_time.summary(),
                        producer_drops: m.producer_drops,
                        color_convert: m.color_convert.summary(),
                        hw_upload: m.hw_upload.summary(),
                        hw_import: m.hw_import.summary(),
                        encode_submit: m.submit.summary(),
                        encode_receive: m.receive.summary(),
                        capture_to_send: Default::default(),
                        datagram_enqueue: Default::default(),
                        expired_frames: 0,
                        send_timeouts: 0,
                        dependent_drops: 0,
                    }
                })
                .collect();
            let _ = tx.try_send(Output::Control(ServerMessage::Performance(metrics)));
            measured = Instant::now();
        }

        // Wait cleanly for the next command (waking at ~60 Hz for cursor/metrics/watch updates).
        match commands.recv_timeout(Duration::from_millis(16)) {
            Ok(cmd) => pending_command = Some(cmd),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

async fn serve(
    conn: Connection,
    hub: Arc<HostHub>,
    peer_version: Option<String>,
    peer_capabilities: Vec<String>,
    mut host_shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let _connection = ConnectionGuard(conn.clone());
    let client = conn.remote_id();
    let viewer_id = hub.next_viewer_id();
    let caps = NegotiatedCapabilities::for_peer(&peer_capabilities);
    log_version_exchange(
        "host",
        "viewer",
        Some(&format!("Viewer {client}")),
        peer_version.as_deref(),
        &caps,
    );
    let (mut send, mut recv) =
        tokio::time::timeout(Duration::from_secs(10), conn.accept_bi()).await??;
    let first = tokio::time::timeout(
        Duration::from_secs(10),
        read_message::<_, ClientMessage>(&mut recv),
    )
    .await??;
    let mut request = match first {
        ClientMessage::List => {
            let sources = tokio::task::spawn_blocking(|| HostSession::open()?.sources()).await??;
            write_message(&mut send, &ServerMessage::Sources(sources)).await?;
            send.finish()?;
            let _ = tokio::time::timeout(Duration::from_secs(3), send.stopped()).await;
            return Ok(());
        }
        ClientMessage::Subscribe(request) => request,
        _ => anyhow::bail!("expected list or subscribe"),
    };
    for warning in request.sanitize_for_host(&caps)? {
        eprintln!("WARNING: Viewer {client}: {warning}");
    }
    let quality_label = if request.quality.is_empty() {
        "balanced"
    } else {
        request.quality.as_str()
    };
    eprintln!(
        "Viewer authenticated: {client}; selection={:?}; audio={}; input={}; quality={quality_label}; adaptive bitrate={}; FEC={} percent",
        request.selection, request.audio, request.input, request.adaptive_bitrate, request.fec
    );
    let congestion = conn
        .paths()
        .iter()
        .find(|p| p.is_selected())
        .and_then(|p| conn.congestion_state(p.id()))
        .map(|c| {
            let controller = c.into_any();
            if controller.is::<noq_proto::congestion::Bbr3>() {
                "bbr3"
            } else if controller.is::<noq_proto::congestion::Cubic>() {
                "cubic"
            } else {
                "unknown"
            }
        })
        .unwrap_or("unknown");
    let auto_quality = EncodeQuality::is_auto(&request.quality);
    let adapt_bitrate = request.qp.is_none() && (request.adaptive_bitrate || auto_quality);
    let control_active = auto_quality || adapt_bitrate;
    let requested_bitrate = request.bitrate;
    let request_fps = request.fps;
    let audio_requested = request.audio;
    let clipboard_requested = request.clipboard && caps.has(cap::CLIPBOARD);
    let clipboard_input_allowed = clipboard_requested && request.input;
    let mic_capable = caps.has(cap::MIC);
    let mic_allowed = mic_capable && request.input;
    let mut mic_session: Option<ActiveHostMic> = None;
    let mut mic_reassembler = Reassembler::default();
    let webcam_capable = caps.has(cap::WEBCAM);
    let webcam_allowed = webcam_capable && request.input;
    let mut webcam_session: Option<ActiveHostWebcam> = None;
    let mut webcam_reassembler = Reassembler::default();
    let mut webcam_recovery = webcam::WebcamRecoveryGate::default();
    let mut last_logged_status = StreamStatus::Active;
    let min_fec = request.fec;
    let explicit_intra_refresh = request.intra_refresh;
    let mut fec = request.fec;
    let host_load = Arc::new(Mutex::new(LiveHostLoad::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let _stop = Stop(stop.clone());
    let (tx, mut rx) = mpsc::channel(8);
    let (commands, command_rx) = std::sync::mpsc::sync_channel(256);
    let (input_tx, input_thread) = if request.input {
        let (input_tx, input_rx) = std::sync::mpsc::sync_channel(512);
        let stop = stop.clone();
        let tx = tx.clone();
        let input_hub = hub.clone();
        let isolated = request.local_isolated_input;
        let env_capture = std::env::var("IROH_VIEW_CAPTURE").unwrap_or_default();
        let effective_capture = if !request.capture.is_empty() && request.capture != "auto" {
            request.capture.as_str()
        } else {
            env_capture.as_str()
        };
        let prefer_uinput = matches!(effective_capture, "kms" | "pipewire");
        let allow_gamepad = request.gamepad && caps.has(cap::GAMEPAD);
        let handle = std::thread::Builder::new()
            .name("remote-input".into())
            .spawn(move || {
                if let Err(e) = input(
                    viewer_id,
                    input_hub,
                    input_rx,
                    tx.clone(),
                    stop,
                    isolated,
                    prefer_uinput,
                    allow_gamepad,
                ) {
                    let _ = tx.blocking_send(Output::Control(ServerMessage::Error(format!(
                        "input: {e:#}"
                    ))));
                }
            })?;
        (Some(input_tx), Some(handle))
    } else {
        (None, None)
    };
    let mut audio_lease = if request.audio {
        Some(hub.audio.subscribe(viewer_id, tx.clone()))
    } else {
        None
    };
    let mut clipboard_lease = if clipboard_requested {
        match hub.clipboard.subscribe(viewer_id, tx.clone()) {
            Ok((lease, backend)) => {
                eprintln!("Viewer {client}: clipboard sync active ({backend})");
                Some(lease)
            }
            Err(e) => {
                eprintln!(
                    "Viewer {client}: clipboard sync unavailable ({e:#}); continuing without clipboard"
                );
                None
            }
        }
    } else {
        None
    };
    let worker_stop = stop.clone();
    let capture_input = input_tx.clone();
    let capture_load = host_load.clone();
    let capture_hub = hub.clone();
    let cursor_capable = caps.has(cap::CURSOR);
    let capture_thread = std::thread::Builder::new()
        .name("video-capture".into())
        .spawn(move || {
            if let Err(e) = capture(
                viewer_id,
                capture_hub,
                request,
                tx.clone(),
                command_rx,
                worker_stop,
                capture_input,
                capture_load,
                cursor_capable,
            ) {
                let _ = tx.blocking_send(Output::Control(ServerMessage::Error(format!(
                    "capture: {e:#}"
                ))));
            }
        })?;
    let (control_tx, mut control_rx) = mpsc::channel(32);
    let reader = ReaderGuard(tokio::spawn(async move {
        while let Ok(maybe_message) = read_message_best_effort::<_, ClientMessage>(&mut recv).await {
            let Some(message) = maybe_message else {
                continue;
            };
            // Input must not wait for capture, encoding, or a congested media send.
            if let ClientMessage::Input(event) = message {
                if let Some(input) = &input_tx {
                    let mut pending = InputCommand::Event(event);
                    let mut attempts = 0u32;
                    loop {
                        match input.try_send(pending) {
                            Ok(()) => break,
                            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return,
                            Err(std::sync::mpsc::TrySendError::Full(cmd)) => {
                                // Coalescable pointer motion can be shed cleanly under burst load;
                                // state-changing keys/buttons/touch retry briefly so input never sticks.
                                if matches!(cmd, InputCommand::Event(Input::Motion { .. })) {
                                    break;
                                }
                                attempts += 1;
                                if attempts > 200 {
                                    break;
                                }
                                pending = cmd;
                                tokio::time::sleep(Duration::from_millis(2)).await;
                            }
                        }
                    }
                }
                continue;
            }
            if control_tx.send(message).await.is_err() {
                break;
            }
        }
    }));
    let mut delivery: HashMap<MediaChannel, Delivery> = HashMap::new();
    let mut active_tracks = 0;
    let mut video_paused = false;
    let mut path_id = None;
    let mut controller: Option<crate::rate::AutoQuality> = None;
    let mut sampled = Instant::now();
    let mut sent_bytes = conn.stats().udp_tx.bytes;
    let mut previous_timeouts = 0;
    let mut timeout_count = 0;
    let mut recovery_requests_window = 0u64;
    let mut prev_producer_drops = 0u64;
    let mut prev_expired_frames = 0u64;
    let mut rate_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    rate_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if *host_shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = host_shutdown.changed() => {
                if *host_shutdown.borrow() {
                    break;
                }
            }
            _ = rate_tick.tick(), if control_active && !video_paused => {
                let now = Instant::now();
                let bytes = conn.stats().udp_tx.bytes;
                let transmitted = ((bytes.saturating_sub(sent_bytes) as f64 * 8.0 / sampled.elapsed().as_secs_f64() / 1000.0) as u64).min(u32::MAX as u64) as u32;
                let (
                    encode_p95_ms,
                    qp_p95,
                    frame_kb_p95,
                    producer_drops,
                    supports_intra_refresh,
                    supports_live_bitrate,
                    initial_tier,
                    live_fps,
                    live_ceiling,
                ) = {
                    let s = host_load.lock().unwrap();
                    (
                        s.encode_p95_ms,
                        s.qp_p95,
                        s.frame_kb_p95,
                        s.producer_drops,
                        s.supports_intra_refresh,
                        s.supports_live_bitrate,
                        s.initial_tier,
                        s.effective_fps,
                        s.max_bitrate_ceiling,
                    )
                };
                let effective_fps = if live_fps > 0 { live_fps } else { request_fps };
                let bitrate_ceiling = if live_ceiling > 0 {
                    live_ceiling
                } else {
                    requested_bitrate
                };
                let drops_delta = producer_drops.saturating_sub(prev_producer_drops);
                prev_producer_drops = producer_drops;
                let total_expired: u64 = delivery.values().map(|d| d.expired).sum();
                let expired_delta = total_expired.saturating_sub(prev_expired_frames);
                prev_expired_frames = total_expired;
                let recovery_requests = std::mem::take(&mut recovery_requests_window);
                let backpressure = timeout_count > previous_timeouts;
                if let Some(path) = conn.paths().iter().find(|p| p.is_selected()) {
                    let control = controller.get_or_insert_with(|| {
                        crate::rate::AutoQuality::new_with_ceiling(
                            auto_quality,
                            adapt_bitrate,
                            initial_tier.unwrap_or(EncodeQuality::Balanced),
                            requested_bitrate.min(bitrate_ceiling),
                            bitrate_ceiling,
                            min_fec,
                            explicit_intra_refresh,
                            path.rtt(),
                        )
                    });
                    if path_id != Some(path.id()) {
                        control.reset_path(path.rtt());
                        path_id = Some(path.id());
                    }
                    let frame_budget_ms = 1000.0 / effective_fps.max(1) as f64;
                    if let Some(update) = control.sample(crate::rate::LoadSample {
                        rtt: path.rtt(),
                        transmitted_kbps: transmitted,
                        backpressure,
                        recovery_requests,
                        encode_p95_ms,
                        frame_budget_ms,
                        qp_p95,
                        producer_drops: drops_delta,
                        expired_frames: expired_delta,
                        tracks: active_tracks,
                        audio: audio_requested,
                        supports_intra_refresh,
                        supports_live_bitrate,
                        max_bitrate_kbps: Some(bitrate_ceiling),
                    }) {
                        fec = update.state.fec;
                        eprintln!(
                            "auto-quality: tier={} bitrate={}k/{}k fec={}% intra_refresh={} (enc_p95={:.1}ms/{:.1}ms qp_p95={:.1} frame_p95={:.0}KB rtt={:.1}ms sent={}k backpressure={} loss_req={})",
                            update.state.tier.as_str(),
                            update.state.bitrate_kbps,
                            bitrate_ceiling,
                            update.state.fec,
                            update.state.intra_refresh,
                            encode_p95_ms,
                            frame_budget_ms,
                            qp_p95,
                            frame_kb_p95,
                            path.rtt().as_secs_f64() * 1000.0,
                            transmitted,
                            backpressure,
                            recovery_requests,
                        );
                        if update.reconfigure_encoder {
                            commands
                                .try_send(CaptureCommand::Reconfigure {
                                    bitrate: update.state.bitrate_kbps,
                                    quality: update.state.tier,
                                    intra_refresh: update.state.intra_refresh,
                                })
                                .context("capture command queue unavailable")?;
                        }
                    }
                }
                sampled = now;
                sent_bytes = bytes;
                previous_timeouts = timeout_count;
            }
            message = control_rx.recv() => {
                let Some(message) = message else { break };
                match message {
                    ClientMessage::Stop => break,
                    ClientMessage::Keyframe(source) => {
                        recovery_requests_window = recovery_requests_window.saturating_add(1);
                        commands.try_send(CaptureCommand::Keyframe(source)).context("capture command queue unavailable")?;
                    }
                    ClientMessage::Action(action) => {
                        eprintln!("Viewer {client}: host action requested: {action:?}");
                        commands.try_send(CaptureCommand::Action(action)).context("capture command queue unavailable")?;
                    }
                    ClientMessage::SetSelection(selection) => {
                        eprintln!("Viewer {client}: switching selection live to {selection:?}");
                        commands.try_send(CaptureCommand::Select(selection)).context("capture command queue unavailable")?;
                    }
                    ClientMessage::SetVideoPaused { paused } => {
                        if video_paused != paused {
                            video_paused = paused;
                            if !paused {
                                sampled = Instant::now();
                                sent_bytes = conn.stats().udp_tx.bytes;
                                previous_timeouts = timeout_count;
                            }
                            eprintln!(
                                "Viewer {client}: video {}",
                                if paused {
                                    "paused (viewer hidden)"
                                } else {
                                    "resumed (viewer visible)"
                                }
                            );
                            let _ = commands.try_send(CaptureCommand::SetPaused(paused));
                        }
                    }
                    ClientMessage::Clipboard { text } => {
                        if !clipboard_input_allowed {
                            eprintln!(
                                "Viewer {client}: remote clipboard write ignored (disabled or read-only session)"
                            );
                        } else if text.len() > MAX_CLIPBOARD_BYTES {
                            eprintln!(
                                "Viewer {client}: remote clipboard write ignored ({} bytes exceeds {} byte limit)",
                                text.len(),
                                MAX_CLIPBOARD_BYTES
                            );
                        } else if !hub.clipboard.write_from_viewer(viewer_id, text) {
                            eprintln!(
                                "Viewer {client}: remote clipboard write ignored (host clipboard unavailable)"
                            );
                        }
                    }
                    ClientMessage::SetMic { enabled } => {
                        if !mic_capable {
                            eprintln!(
                                "Viewer {client}: virtual microphone request ignored (capability not negotiated)"
                            );
                            continue;
                        }
                        if enabled {
                            if !mic_allowed {
                                let detail = "session is read-only (--no-input)";
                                eprintln!(
                                    "Viewer {client}: virtual microphone unavailable ({detail})"
                                );
                                write_message(
                                    &mut send,
                                    &ServerMessage::MicStatus {
                                        active: false,
                                        detail: detail.into(),
                                    },
                                )
                                .await?;
                                continue;
                            }
                            if let Some(active) = &mic_session {
                                write_message(
                                    &mut send,
                                    &ServerMessage::MicStatus {
                                        active: true,
                                        detail: format!(
                                            "{} ({})",
                                            active.session.description, active.session.source_name
                                        ),
                                    },
                                )
                                .await?;
                                continue;
                            }
                            let claim = match hub.mic.try_claim(viewer_id, client) {
                                Ok(claim) => claim,
                                Err(other_client) => {
                                    let detail = format!(
                                        "virtual microphone already in use by viewer {other_client}"
                                    );
                                    eprintln!(
                                        "Viewer {client}: virtual microphone unavailable ({detail})"
                                    );
                                    write_message(
                                        &mut send,
                                        &ServerMessage::MicStatus {
                                            active: false,
                                            detail,
                                        },
                                    )
                                    .await?;
                                    continue;
                                }
                            };
                            mic_reassembler = Reassembler::default();
                            match tokio::task::spawn_blocking(move || HostMicSession::start(client))
                                .await
                            {
                                Ok(Ok(session)) => {
                                    let detail = format!(
                                        "{} ({})",
                                        session.description, session.source_name
                                    );
                                    eprintln!(
                                        "Viewer {client}: virtual microphone active ({detail})"
                                    );
                                    mic_session = Some(ActiveHostMic {
                                        session,
                                        _claim: claim,
                                    });
                                    write_message(
                                        &mut send,
                                        &ServerMessage::MicStatus {
                                            active: true,
                                            detail,
                                        },
                                    )
                                    .await?;
                                }
                                Ok(Err(e)) => {
                                    drop(claim);
                                    let detail = format!("{e:#}");
                                    eprintln!(
                                        "Viewer {client}: virtual microphone unavailable ({detail})"
                                    );
                                    write_message(
                                        &mut send,
                                        &ServerMessage::MicStatus {
                                            active: false,
                                            detail,
                                        },
                                    )
                                    .await?;
                                }
                                Err(e) => {
                                    drop(claim);
                                    let detail = format!("{e:#}");
                                    eprintln!(
                                        "Viewer {client}: virtual microphone unavailable ({detail})"
                                    );
                                    write_message(
                                        &mut send,
                                        &ServerMessage::MicStatus {
                                            active: false,
                                            detail,
                                        },
                                    )
                                    .await?;
                                }
                            }
                        } else {
                            if let Some(active) = mic_session.take() {
                                let _ = tokio::task::spawn_blocking(move || drop(active)).await;
                                eprintln!("Viewer {client}: virtual microphone stopped");
                            }
                            mic_reassembler = Reassembler::default();
                            write_message(
                                &mut send,
                                &ServerMessage::MicStatus {
                                    active: false,
                                    detail: String::new(),
                                },
                            )
                            .await?;
                        }
                    }
                    ClientMessage::SetWebcam {
                        enabled,
                        width,
                        height,
                        fps,
                    } => {
                        if !webcam_capable {
                            eprintln!(
                                "Viewer {client}: virtual webcam request ignored (capability not negotiated)"
                            );
                            continue;
                        }
                        if enabled {
                            if !webcam_allowed {
                                let detail = "session is read-only (--no-input)";
                                eprintln!(
                                    "Viewer {client}: virtual webcam unavailable ({detail})"
                                );
                                write_message(
                                    &mut send,
                                    &ServerMessage::WebcamStatus {
                                        active: false,
                                        detail: detail.into(),
                                    },
                                )
                                .await?;
                                continue;
                            }
                            if let Some(active) = &webcam_session {
                                write_message(
                                    &mut send,
                                    &ServerMessage::WebcamStatus {
                                        active: true,
                                        detail: format!(
                                            "{} ({})",
                                            active.session.description, active.session.device_name
                                        ),
                                    },
                                )
                                .await?;
                                continue;
                            }
                            let claim = match hub.webcam.try_claim(viewer_id, client) {
                                Ok(claim) => claim,
                                Err(other_client) => {
                                    let detail = format!(
                                        "virtual webcam already in use by viewer {other_client}"
                                    );
                                    eprintln!(
                                        "Viewer {client}: virtual webcam unavailable ({detail})"
                                    );
                                    write_message(
                                        &mut send,
                                        &ServerMessage::WebcamStatus {
                                            active: false,
                                            detail,
                                        },
                                    )
                                    .await?;
                                    continue;
                                }
                            };
                            let (nw, nh, nfps) = webcam::normalize_webcam_params(width, height, fps);
                            webcam_reassembler = Reassembler::default();
                            webcam_recovery = webcam::WebcamRecoveryGate::default();
                            match tokio::task::spawn_blocking(move || {
                                HostWebcamSession::start(client, nw, nh, nfps)
                            })
                            .await
                            {
                                Ok(Ok(session)) => {
                                    let detail = format!(
                                        "{} ({}, {}x{}@{}fps)",
                                        session.description, session.device_name, nw, nh, nfps
                                    );
                                    eprintln!("Viewer {client}: virtual webcam active ({detail})");
                                    webcam_session = Some(ActiveHostWebcam {
                                        session,
                                        _claim: claim,
                                    });
                                    write_message(
                                        &mut send,
                                        &ServerMessage::WebcamStatus {
                                            active: true,
                                            detail,
                                        },
                                    )
                                    .await?;
                                }
                                Ok(Err(e)) => {
                                    drop(claim);
                                    let detail = format!("{e:#}");
                                    eprintln!(
                                        "Viewer {client}: virtual webcam unavailable ({detail})"
                                    );
                                    write_message(
                                        &mut send,
                                        &ServerMessage::WebcamStatus {
                                            active: false,
                                            detail,
                                        },
                                    )
                                    .await?;
                                }
                                Err(e) => {
                                    drop(claim);
                                    let detail = format!("{e:#}");
                                    eprintln!(
                                        "Viewer {client}: virtual webcam unavailable ({detail})"
                                    );
                                    write_message(
                                        &mut send,
                                        &ServerMessage::WebcamStatus {
                                            active: false,
                                            detail,
                                        },
                                    )
                                    .await?;
                                }
                            }
                        } else {
                            if let Some(active) = webcam_session.take() {
                                let _ = tokio::task::spawn_blocking(move || drop(active)).await;
                                eprintln!("Viewer {client}: virtual webcam stopped");
                            }
                            webcam_reassembler = Reassembler::default();
                            webcam_recovery = webcam::WebcamRecoveryGate::default();
                            write_message(
                                &mut send,
                                &ServerMessage::WebcamStatus {
                                    active: false,
                                    detail: String::new(),
                                },
                            )
                            .await?;
                        }
                    }
                    _ => (),
                }
            }
            packet = conn.read_datagram(), if mic_allowed || webcam_allowed => {
                if let Ok(packet) = packet
                    && packet.len() >= HEADER
                {
                    let channel = MediaChannel::from_wire(u64::from_be_bytes(
                        packet[4..12].try_into().unwrap(),
                    ));
                    if channel.is_audio() {
                        if let Some(active) = &mic_session
                            && let Ok(Some(frame)) = mic_reassembler.push(&packet)
                            && let Some(mic_tx) = &active.session.tx
                        {
                            let _ = mic_tx.try_send(frame);
                        }
                    } else if channel.is_webcam()
                        && let Some(active) = &webcam_session
                    {
                        let now = Instant::now();
                        let frame_opt = webcam_reassembler.push(&packet).ok().flatten();
                        let mut need_keyframe = false;
                        if webcam_reassembler.take_loss_signal().is_some()
                            && webcam_recovery.on_packet_loss(now)
                        {
                            need_keyframe = true;
                        }
                        if let Some(frame) = frame_opt {
                            let decision =
                                webcam_recovery.observe_frame(frame.sequence, frame.key, now);
                            if decision.request_keyframe {
                                need_keyframe = true;
                            }
                            if decision.decode
                                && let Some(cam_tx) = &active.session.tx
                                && cam_tx.try_send(frame).is_err()
                                && webcam_recovery.on_decode_error(now)
                            {
                                need_keyframe = true;
                            }
                        }
                        if need_keyframe {
                            let _ = write_message(&mut send, &ServerMessage::WebcamKeyframe).await;
                        }
                    }
                }
            }
            output = rx.recv() => {
                let Some(output) = output else { break };
                match output {
                    Output::Control(mut message) => {
                        let send_allowed = match &mut message {
                            ServerMessage::Sources(sources) => {
                                active_tracks = sources.len();
                                if sources.is_empty() {
                                    eprintln!(
                                        "Viewer {client}: waiting for a matching mapped source; no video to send yet."
                                    );
                                }
                                delivery.retain(|ch, _| match ch {
                                    MediaChannel::Audio => true,
                                    MediaChannel::Video(id) => {
                                        sources.iter().any(|s| s.id == id.get())
                                    }
                                });
                                true
                            }
                            ServerMessage::Encoder {
                                source,
                                name,
                                capture,
                                fec: enc_fec,
                                ..
                            } => {
                                *enc_fec = fec;
                                eprintln!(
                                    "Viewer {client}: source 0x{source:x} uses {name}; capture={capture}"
                                );
                                true
                            }
                            ServerMessage::Error(error) => {
                                eprintln!("Viewer {client}: stream error: {error}");
                                true
                            }
                            ServerMessage::Performance(metrics) => {
                                for timing in metrics {
                                    timing.congestion = congestion.into();
                                    timing.fec = fec;
                                    if let Ok(ch) = MediaChannel::video(timing.source)
                                        && let Some(sent) = delivery.get(&ch)
                                    {
                                        timing.capture_to_send = sent.capture_to_send.summary();
                                        timing.datagram_enqueue = sent.enqueue.summary();
                                        timing.expired_frames = sent.expired;
                                        timing.send_timeouts = sent.timeouts;
                                        timing.dependent_drops = sent.dependent;
                                    }
                                }
                                true
                            }
                            ServerMessage::Status(status) => {
                                if last_logged_status != *status {
                                    last_logged_status = status.clone();
                                    eprintln!(
                                        "Viewer {client}: stream status: {}",
                                        status.log_summary()
                                    );
                                }
                                caps.has(cap::STATUS)
                            }
                            ServerMessage::Monitors(_) => caps.has(cap::MONITORS),
                            ServerMessage::Apps(_) => caps.has(cap::APPS),
                            ServerMessage::CursorShape { .. } | ServerMessage::CursorPos { .. } => {
                                caps.has(cap::CURSOR)
                            }
                            ServerMessage::Clipboard { .. } => clipboard_requested,
                            ServerMessage::MicStatus { active, detail } => {
                                if *active {
                                    eprintln!("Viewer {client}: virtual microphone active ({detail})");
                                } else if !detail.is_empty() {
                                    eprintln!(
                                        "Viewer {client}: virtual microphone unavailable ({detail})"
                                    );
                                }
                                mic_capable
                            }
                            ServerMessage::WebcamStatus { active, detail } => {
                                if *active {
                                    eprintln!("Viewer {client}: virtual webcam active ({detail})");
                                } else if !detail.is_empty() {
                                    eprintln!(
                                        "Viewer {client}: virtual webcam unavailable ({detail})"
                                    );
                                }
                                webcam_capable
                            }
                            ServerMessage::WebcamKeyframe => webcam_capable,
                            ServerMessage::GamepadRumble { .. } => caps.has(cap::GAMEPAD),
                        };
                        if send_allowed {
                            write_message(&mut send, &message).await?;
                        }
                    }
                    Output::Frame(frame, captured, enqueued) => {
                        let state = delivery.entry(frame.channel).or_default();
                        let now = Instant::now();
                        let Some(deadline) = state.deadline(&frame, captured, enqueued, now) else {
                            if let Some(vid) = state.request_recovery(frame.channel, now) {
                                let _ = commands.try_send(CaptureCommand::Keyframe(vid));
                            }
                            continue;
                        };
                        let mtu = conn.max_datagram_size().context("peer does not support datagrams")?;
                        let packets = if frame.channel.is_audio() || fec == 0 {
                            fragments(&frame, mtu)?
                        } else {
                            fragments_with_fec(&frame, mtu, fec)?
                        };
                        let total_bytes: usize = packets.iter().map(|p| p.len()).sum();
                        let mut complete = true;
                        let mut backpressure = false;
                        // Fast path: enqueue the entire frame in one QUIC lock hold + driver wakeup
                        // when send buffer space covers the whole batch. For oversized frames
                        // (> 64 KB, e.g. 4K IDR keyframes) on non-loopback links (RTT >= 2 ms),
                        // split into ~32 KB micro-bursts to prevent Wi-Fi/router tail drops.
                        let path_rtt = conn
                            .paths()
                            .iter()
                            .find(|p| p.is_selected())
                            .map(|p| p.rtt())
                            .unwrap_or_default();
                        let pacing_fps = {
                            let f = host_load.lock().unwrap().effective_fps;
                            if f > 0 { f } else { request_fps }
                        };
                        let mut sent = 0usize;
                        if let Some((chunk_pkts, gap)) =
                            burst_pacing_plan(total_bytes, packets.len(), pacing_fps, path_rtt)
                        {
                            let mut chunks = packets.chunks(chunk_pkts).peekable();
                            while let Some(chunk) = chunks.next() {
                                let now_c = Instant::now();
                                if now_c >= deadline {
                                    break;
                                }
                                let chunk_bytes: usize = chunk.iter().map(|p| p.len()).sum();
                                if conn.datagram_send_buffer_space() < chunk_bytes {
                                    break;
                                }
                                let n = conn.send_many_datagrams(chunk)?;
                                sent += n;
                                if n < chunk.len() {
                                    break;
                                }
                                if chunks.peek().is_some() && now_c + gap < deadline {
                                    tokio::time::sleep(gap).await;
                                }
                            }
                        } else if Instant::now() < deadline
                            && conn.datagram_send_buffer_space() >= total_bytes
                        {
                            sent = conn.send_many_datagrams(&packets)?;
                        }
                        for packet in packets.into_iter().skip(sent) {
                            // Count time already spent capturing, encoding, and waiting in the queue.
                            if Instant::now() >= deadline {
                                complete = false;
                                break;
                            }
                            match tokio::time::timeout_at(deadline.into(), conn.send_datagram_wait(packet)).await {
                                Ok(result) => result?,
                                Err(_) => { complete = false; backpressure = true; break; }
                            }
                        }
                        state.enqueue.record(now.elapsed());
                        if complete {
                            state.delivered(frame.key);
                            if !state.started {
                                state.started = true;
                                match frame.channel {
                                    MediaChannel::Audio => {
                                        eprintln!(
                                            "Viewer {client}: audio started; first Opus packet submitted to Iroh."
                                        );
                                    }
                                    MediaChannel::Video(vid) => {
                                        eprintln!(
                                            "Viewer {client}: video started for source 0x{:x}; first encoded frame submitted to Iroh.",
                                            vid.get()
                                        );
                                    }
                                }
                            }
                        } else {
                            state.timeouts += 1;
                            if backpressure { timeout_count += 1; }
                            state.waiting = !frame.channel.is_audio();
                            if let Some(vid) = state.request_recovery(frame.channel, Instant::now()) {
                                let _ = commands.try_send(CaptureCommand::Keyframe(vid));
                            }
                        }
                    }
                }
            }
        }
    }
    drop(reader);
    stop.store(true, Ordering::Relaxed);
    drop(commands);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = capture_thread.join();
    })
    .await;
    if let Some(active) = mic_session.take() {
        let _ = tokio::task::spawn_blocking(move || drop(active)).await;
    }
    if let Some(active) = webcam_session.take() {
        let _ = tokio::task::spawn_blocking(move || drop(active)).await;
    }
    if let Some(lease) = audio_lease.take() {
        let _ = tokio::task::spawn_blocking(move || drop(lease)).await;
    }
    if let Some(lease) = clipboard_lease.take() {
        let _ = tokio::task::spawn_blocking(move || drop(lease)).await;
    }
    if let Some(handle) = input_thread {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = handle.join();
        })
        .await;
    }
    conn.close(0u32.into(), b"stream ended");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_frames_do_not_receive_a_new_send_budget() {
        let captured = Instant::now();
        let mut state = Delivery::default();
        state.started = true;
        let vid1 = MediaChannel::video(1).unwrap();
        let mut frame = MediaFrame {
            channel: vid1,
            sequence: 1,
            key: false,
            data: vec![1],
        };
        assert_eq!(
            state.deadline(&frame, captured, captured, captured + Duration::from_millis(40)),
            Some(captured + MAX_FRAME_AGE)
        );
        let now = captured + MAX_FRAME_AGE;
        assert!(state.deadline(&frame, captured, captured, now).is_none());
        assert_eq!(state.request_recovery(vid1, now), Some(1));
        assert_eq!(state.request_recovery(vid1, now), None);
        assert!(state.deadline(&frame, now, now, now).is_none());
        frame.key = true;
        assert!(state.deadline(&frame, now, now, now).is_some());
        state.delivered(true);
        frame.key = false;
        assert!(state.deadline(&frame, now, now, now).is_some());
        assert_eq!((state.expired, state.dependent), (1, 1));
    }

    #[test]
    fn slow_encode_does_not_expire_freshly_enqueued_frames() {
        let captured = Instant::now();
        let enqueued = captured + Duration::from_millis(120);
        let now = enqueued + Duration::from_millis(1);
        let mut state = Delivery::default();
        let vid1 = MediaChannel::video(1).unwrap();
        let key = MediaFrame {
            channel: vid1,
            sequence: 1,
            key: true,
            data: vec![1],
        };
        assert_eq!(
            state.deadline(&key, captured, enqueued, now),
            Some(now + KEYFRAME_SEND_BUDGET)
        );
        state.delivered(true);
        state.started = true;
        let pframe = MediaFrame {
            channel: vid1,
            sequence: 2,
            key: false,
            data: vec![2],
        };
        assert_eq!(
            state.deadline(&pframe, captured, enqueued, now),
            Some(now + SEND_BUDGET)
        );
        // Even an older recovery keyframe is never dropped while waiting to start/recover.
        state.waiting = true;
        let late = enqueued + MAX_FRAME_AGE + Duration::from_millis(50);
        assert_eq!(
            state.deadline(&key, captured, enqueued, late),
            Some(late + KEYFRAME_SEND_BUDGET)
        );
        assert_eq!(state.expired, 0);
    }

    #[test]
    fn expired_audio_does_not_request_a_video_keyframe() {
        let captured = Instant::now();
        let now = captured + MAX_FRAME_AGE;
        let mut state = Delivery::default();
        let frame = MediaFrame {
            channel: MediaChannel::Audio,
            sequence: 1,
            key: true,
            data: vec![1],
        };
        assert!(state.deadline(&frame, captured, captured, now).is_none());
        assert_eq!(state.request_recovery(MediaChannel::Audio, now), None);
        assert!(state.deadline(&frame, now, now, now).is_some());
    }

    #[test]
    fn burst_pacing_only_paces_large_frames_on_non_loopback_links() {
        // Normal P-frame or loopback RTT: zero pacing delay.
        assert!(burst_pacing_plan(40_000, 35, 60, Duration::from_millis(20)).is_none());
        assert!(burst_pacing_plan(250_000, 210, 60, Duration::from_micros(200)).is_none());
        // 250 KB 4K IDR on a 15 ms WAN link: splits into ~32 KB micro-bursts within ~5.5 ms total.
        let (chunk_pkts, gap) =
            burst_pacing_plan(250_000, 210, 60, Duration::from_millis(15)).unwrap();
        assert!(chunk_pkts >= 20 && chunk_pkts <= 32, "chunk_pkts={chunk_pkts}");
        let chunks = 210usize.div_ceil(chunk_pkts);
        let total_spread = gap * (chunks as u32 - 1);
        assert!(
            total_spread <= Duration::from_millis(6),
            "spread too wide: {total_spread:?}"
        );
    }

    #[test]
    fn host_capture_decision_combines_idle_skip_resume_keyframe_and_keepalive() {
        // Static frame with idle skip on and recent capture: skip to save CPU/GPU/bandwidth.
        assert!(!should_capture_frame(
            true,
            0,
            false,
            0,
            false,
            false,
            Duration::from_millis(100),
        ));
        // Pending post-scene-change refinement burst captures static frames even with zero damage
        // so high-QP transitions sharpen quickly, unless a MapNotify is actively settling.
        assert!(should_capture_frame(
            true,
            0,
            false,
            5,
            false,
            false,
            Duration::from_millis(16),
        ));
        assert!(!should_capture_frame(
            true,
            0,
            false,
            5,
            false,
            true,
            Duration::from_millis(16),
        ));
        // Resume from viewer pause sets key_requested=true -> must capture immediately even on a
        // 100% static desktop with zero damage (and even while settling).
        assert!(should_capture_frame(
            true,
            0,
            true,
            0,
            false,
            true,
            Duration::from_millis(16),
        ));
        // Any damage immediately wakes capture when not settling.
        assert!(should_capture_frame(
            true,
            0,
            false,
            0,
            true,
            false,
            Duration::from_millis(16),
        ));
        // While a root MapNotify/UnmapNotify is settling, defer normal & keepalive captures so
        // newly mapped windows finish painting their Expose event before CopyArea(root).
        assert!(!should_capture_frame(
            true,
            0,
            false,
            0,
            true,
            true,
            IDLE_KEEPALIVE_INTERVAL + Duration::from_millis(100),
        ));
        // Warmup frames always capture so initial decode pipeline fills.
        assert!(should_capture_frame(
            true,
            1,
            false,
            0,
            false,
            true,
            Duration::from_millis(16),
        ));
        // Idle keepalive fires at 900 ms (< viewer's 2 s stall threshold and 30 s watchdog).
        assert!(!should_capture_frame(
            true,
            0,
            false,
            0,
            false,
            false,
            IDLE_KEEPALIVE_INTERVAL - Duration::from_millis(1),
        ));
        assert!(should_capture_frame(
            true,
            0,
            false,
            0,
            false,
            false,
            IDLE_KEEPALIVE_INTERVAL,
        ));
        // Disabling idle skip (IROH_VIEW_IDLE_SKIP=0) always captures.
        assert!(should_capture_frame(
            false,
            0,
            false,
            0,
            false,
            true,
            Duration::from_millis(1),
        ));
    }

    #[test]
    fn refine_policy_arms_on_damaged_scene_cut_terminates_monotonically_and_cancels_when_crisp() {
        let vbv = 750_000; // 500 ms at 12 Mbps
        let burst = refine_burst_frames(60);
        assert_eq!(burst, 30);

        // Damaged high-QP scene cut arms full ~0.5 s refinement burst.
        assert_eq!(
            evaluate_refine_action(true, false, 0, 175_000, Some(36.0), 12_000, 60, vbv),
            RefineAction::Arm(burst)
        );
        // Damaged near-VBV burst also arms even without QP side data.
        assert_eq!(
            evaluate_refine_action(true, false, 0, 500_000, None, 12_000, 60, vbv),
            RefineAction::Arm(burst)
        );
        // Keyframe with high QP arms refinement even if damage wasn't flagged.
        assert_eq!(
            evaluate_refine_action(false, true, 0, 250_000, Some(34.0), 12_000, 60, vbv),
            RefineAction::Arm(burst)
        );
        // CRITICAL termination invariant: static refinement frame (`!damaged && !is_key`)
        // MUST NEVER re-arm even if QP remains stuck high (e.g. 50.0 under tight bitrate),
        // guaranteeing idle-skip always resumes within <= burst frames.
        assert_eq!(
            evaluate_refine_action(false, false, 5, 0, Some(50.0), 12_000, 60, vbv),
            RefineAction::Keep
        );
        assert_eq!(
            evaluate_refine_action(false, false, 0, 0, Some(50.0), 12_000, 60, vbv),
            RefineAction::Keep
        );
        // Once QP drops <= 22 and residual is small on a static refinement frame, cancel early.
        assert_eq!(
            evaluate_refine_action(false, false, 18, 4_000, Some(20.0), 12_000, 60, vbv),
            RefineAction::Cancel
        );
        // Already-crisp damaged frame does not waste refinement frames.
        assert_eq!(
            evaluate_refine_action(true, false, 0, 12_000, Some(18.0), 12_000, 60, vbv),
            RefineAction::Keep
        );

        // End-to-end interaction with `should_capture_frame`: damaged scene cut -> refinement
        // burst captures statically -> guaranteed return to 1 Hz idle-skip even under high QP.
        let mut remaining: u8 = 0;
        let mut static_captures = 0u32;
        if let RefineAction::Arm(b) =
            evaluate_refine_action(true, false, remaining, 175_000, Some(36.0), 12_000, 60, vbv)
        {
            remaining = b;
        }
        for _tick in 0..100 {
            if !should_capture_frame(
                true,
                0,
                false,
                remaining,
                false,
                false,
                Duration::from_millis(16),
            ) {
                break;
            }
            remaining = remaining.saturating_sub(1);
            static_captures += 1;
            match evaluate_refine_action(
                false,
                false,
                remaining,
                1_000,
                Some(42.0),
                12_000,
                60,
                vbv,
            ) {
                RefineAction::Arm(b) => remaining = remaining.max(b),
                RefineAction::Cancel => remaining = 0,
                RefineAction::Keep => {}
            }
        }
        assert_eq!(static_captures, u32::from(burst));
        assert_eq!(remaining, 0);
        assert!(!should_capture_frame(
            true,
            0,
            false,
            remaining,
            false,
            false,
            Duration::from_millis(16),
        ));
    }

    #[test]
    fn shared_track_rejects_subscriber_once_last_viewer_marks_track_dead() {
        let key = EncodeKey {
            source_id: 1,
            width: 640,
            height: 360,
            fps: 60,
            bitrate_bucket_kbps: 4_000,
            encoder_choice: "libx264".into(),
            capture_choice: "auto".into(),
            qp: None,
            bit10: false,
            hdr: false,
            yuv444: false,
            intra_refresh: false,
            quality: EncodeQuality::Balanced,
            mirror_guard: false,
            cursor_metadata: false,
            is_locked: false,
        };
        let (tx1, _rx1) = mpsc::channel(4);
        let (st_tx1, _st_rx1) = std::sync::mpsc::sync_channel(4);
        let track = SharedTrack {
            key: Mutex::new(key),
            source: Source {
                id: 1,
                title: "test".into(),
                app: String::new(),
                kind: "screen".into(),
                x: 0,
                y: 0,
                width: 640,
                height: 360,
                parent: None,
                primary: true,
                refresh_hz: Some(60),
            },
            encoder_name: "libx264".into(),
            capture_name: Mutex::new("test".into()),
            qp: None,
            low_power: false,
            fps: 60,
            supports_live_bitrate: true,
            gpu_conversion: false,
            target_bitrate: AtomicU32::new(4_000),
            refine_remaining: Arc::new(AtomicU8::new(0)),
            warmup_frames: Arc::new(AtomicU8::new(0)),
            keyframe: Arc::new(AtomicBool::new(false)),
            subscribers: Arc::new(Mutex::new(vec![TrackSubscriber {
                viewer: ViewerId(1),
                sequence: Arc::new(AtomicU64::new(0)),
                tx: tx1,
                status_tx: st_tx1,
                send_cursor: false,
            }])),
            metrics: Arc::new(Mutex::new(TrackMetrics::default())),
            latest_cursor_shape: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            alive: Arc::new(AtomicBool::new(true)),
            capture_thread: Mutex::new(None),
        };

        // Last viewer drops -> atomically marks track dead.
        assert!(track.remove_subscriber_and_mark_dead_if_empty(ViewerId(1)));
        assert!(!track.is_alive());

        // A concurrent viewer attempting to attach to this tearing-down track must be rejected
        // so `HostTrackHub::subscribe` retries and spawns a fresh live track.
        let (tx2, _rx2) = mpsc::channel(4);
        let (st_tx2, _st_rx2) = std::sync::mpsc::sync_channel(4);
        let err = track.try_add_subscriber(TrackSubscriber {
            viewer: ViewerId(2),
            sequence: Arc::new(AtomicU64::new(0)),
            tx: tx2,
            status_tx: st_tx2,
            send_cursor: false,
        });
        assert!(err.is_err(), "dead track must reject late subscriber");
        assert_eq!(track.subscriber_count(), 0);
    }
}
