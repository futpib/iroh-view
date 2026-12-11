use crate::{audio, codec::Encoder, connection, protocol::*, x11};
use anyhow::{Context, Result, ensure};
use iroh::{EndpointId, endpoint::Connection};
use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::UnixListener,
    sync::{Semaphore, mpsc},
};

type Grants = Arc<Mutex<HashMap<EndpointId, Instant>>>;
struct Published {
    socket: PathBuf,
    info: PathBuf,
    _lock: File,
}
impl Drop for Published {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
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
struct ReaderGuard(tokio::task::JoinHandle<()>);
impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub async fn run(session: Option<String>, no_relay: bool) -> Result<()> {
    let display = x11::Display::open()?;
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
    drop(display);
    let endpoint = connection::endpoint(no_relay).await?;
    if !no_relay {
        let _ = tokio::time::timeout(Duration::from_secs(3), endpoint.online()).await;
    }
    let grants: Grants = Arc::default();
    let limit = Arc::new(Semaphore::new(8));
    eprintln!(
        "Publishing session {name}; X11 display {display_name}; endpoint {}",
        endpoint.id()
    );
    eprintln!("Host ready: waiting for an authenticated viewer; video has not started.");
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = terminate.recv() => break,
            accept = listener.accept() => {
                let (mut socket, _) = accept?;
                if socket.peer_cred()?.uid() != unsafe { libc::geteuid() } { continue; }
                let Ok(permit) = limit.clone().try_acquire_owned() else { continue };
                let grants = grants.clone(); let endpoint = endpoint.clone(); let name = name.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let result: Result<()> = async {
                        let request: BootstrapRequest = tokio::time::timeout(Duration::from_secs(5), read_message(&mut socket)).await??;
                        ensure!(request.version == VERSION, "incompatible protocol");
                        {
                            let mut grants = grants.lock().unwrap(); grants.retain(|_, t| t.elapsed() < Duration::from_secs(30));
                            ensure!(grants.len() < 64, "too many pending authorizations");
                            grants.insert(request.client, Instant::now());
                        }
                        write_message(&mut socket, &BootstrapReply { version: VERSION, addr: endpoint.addr(), session: name }).await
                    }.await;
                    if let Err(e) = result { eprintln!("bootstrap: {e:#}"); }
                });
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let Ok(permit) = limit.clone().try_acquire_owned() else { incoming.refuse(); continue };
                let grants = grants.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let result: Result<()> = async {
                        let conn = tokio::time::timeout(Duration::from_secs(10), incoming).await??;
                        let authorized = grants.lock().unwrap().remove(&conn.remote_id()).is_some_and(|t| t.elapsed() < Duration::from_secs(30));
                        if !authorized { conn.close(1u32.into(), b"SSH or local bootstrap required"); return Ok(()); }
                        serve(conn).await
                    }.await;
                    if let Err(e) = result { eprintln!("client: {e:#}"); }
                });
            }
        }
    }
    endpoint.close().await;
    Ok(())
}

enum Output {
    Control(ServerMessage),
    Frame(MediaFrame, Instant),
}

const MAX_FRAME_AGE: Duration = Duration::from_millis(50);
const SEND_BUDGET: Duration = Duration::from_millis(20);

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
    fn deadline(&mut self, frame: &MediaFrame, captured: Instant, now: Instant) -> Option<Instant> {
        self.capture_to_send.record(now.duration_since(captured));
        if now >= captured + MAX_FRAME_AGE {
            self.expired += 1;
            self.waiting = frame.source != 0;
            return None;
        }
        if self.waiting && !frame.key {
            self.dependent += 1;
            return None;
        }
        Some((now + SEND_BUDGET).min(captured + MAX_FRAME_AGE))
    }

    fn request_recovery(&mut self, source: u64, now: Instant) -> bool {
        if source != 0
            && self.waiting
            && self
                .last_request
                .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(100))
        {
            self.last_request = Some(now);
            true
        } else {
            false
        }
    }

    fn delivered(&mut self, key: bool) {
        if key {
            self.waiting = false;
            self.last_request = None;
        }
    }
}
struct Track {
    source: Source,
    capture: x11::Capture,
    encoder: Encoder,
    key: bool,
    capture_failures: u32,
    capture_time: crate::metrics::Samples,
    encode_time: crate::metrics::Samples,
    producer_drops: u64,
}

enum InputCommand {
    Sources(Vec<Source>),
    Event(Input),
}

enum CaptureCommand {
    Keyframe(u64),
    Bitrate(u32),
}

fn input(commands: std::sync::mpsc::Receiver<InputCommand>, stop: Arc<AtomicBool>) -> Result<()> {
    let mut sink = x11::InputSink::new()?;
    let mut sources: Vec<Source> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        match commands.recv_timeout(Duration::from_millis(100)) {
            Ok(InputCommand::Sources(selected)) => {
                if sources
                    .iter()
                    .any(|old| !selected.iter().any(|new| new.id == old.id))
                {
                    sink.apply(&Input::ReleaseAll, &[]);
                }
                sources = selected;
            }
            Ok(InputCommand::Event(event)) => sink.apply(&event, &sources),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

fn capture(
    request: StreamRequest,
    tx: mpsc::Sender<Output>,
    commands: std::sync::mpsc::Receiver<CaptureCommand>,
    stop: Arc<AtomicBool>,
    input: Option<std::sync::mpsc::SyncSender<InputCommand>>,
) -> Result<()> {
    let display = x11::Display::open()?;
    let mut tracks: HashMap<u64, Track> = HashMap::new();
    let mut sequences: HashMap<u64, u64> = HashMap::new();
    let mut sources = Vec::new();
    let mut initialized = false;
    let mut bitrate = request.bitrate;
    let mut measured = Instant::now();
    let mut refresh = Instant::now() - Duration::from_secs(1);
    let period = Duration::from_secs_f64(1.0 / request.fps as f64);
    while !stop.load(Ordering::Relaxed) {
        let start = Instant::now();
        if refresh.elapsed() >= Duration::from_millis(250) {
            let selected = display.select(&request.selection)?;
            ensure!(
                initialized
                    || !selected.is_empty()
                    || matches!(request.selection, Selection::App(_)),
                "selected window or monitor does not exist"
            );
            if !initialized || selected != sources {
                initialized = true;
                if let Some(input) = &input {
                    input.send(InputCommand::Sources(selected.clone()))?;
                }
                tx.blocking_send(Output::Control(ServerMessage::Sources(selected.clone())))?;
                let ids: HashSet<_> = selected.iter().map(|s| s.id).collect();
                tracks.retain(|id, _| ids.contains(id));
                for source in &selected {
                    if tracks.get(&source.id).is_some_and(|t| {
                        t.source.width != source.width || t.source.height != source.height
                    }) {
                        tracks.remove(&source.id);
                    }
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        tracks.entry(source.id)
                    {
                        let encoder = Encoder::new(
                            source.width,
                            source.height,
                            request.fps,
                            bitrate,
                            &request.encoder,
                            request.qp,
                        )?;
                        let capture = x11::Capture::new(source, encoder.gpu_conversion())?;
                        eprintln!(
                            "Source ready: {} 0x{:x} {:?}, {}x{}; encoder={}; capture={}",
                            source.kind,
                            source.id,
                            source.title,
                            source.width & !1,
                            source.height & !1,
                            encoder.name,
                            capture.name()
                        );
                        tx.blocking_send(Output::Control(ServerMessage::Encoder {
                            source: source.id,
                            name: encoder.name.clone(),
                            capture: capture.name().into(),
                            qp: encoder.qp,
                            adaptive_bitrate: request.adaptive_bitrate,
                            fec: request.fec,
                        }))?;
                        entry.insert(Track {
                            source: source.clone(),
                            capture,
                            encoder,
                            key: true,
                            capture_failures: 0,
                            capture_time: Default::default(),
                            encode_time: Default::default(),
                            producer_drops: 0,
                        });
                    }
                }
                sources = selected;
            }
            refresh = Instant::now();
        }
        for command in commands.try_iter() {
            match command {
                CaptureCommand::Keyframe(id) => {
                    if let Some(t) = tracks.get_mut(&id) {
                        t.key = true;
                    }
                }
                CaptureCommand::Bitrate(next) => {
                    if !request.adaptive_bitrate || next == bitrate {
                        continue;
                    }
                    bitrate = next;
                    for track in tracks.values_mut() {
                        let encoder = Encoder::new(
                            track.source.width,
                            track.source.height,
                            request.fps,
                            bitrate,
                            &request.encoder,
                            None,
                        )?;
                        track.capture = x11::Capture::new(&track.source, encoder.gpu_conversion())?;
                        track.encoder = encoder;
                        track.key = true;
                        tx.blocking_send(Output::Control(ServerMessage::Encoder {
                            source: track.source.id,
                            name: track.encoder.name.clone(),
                            capture: track.capture.name().into(),
                            qp: None,
                            adaptive_bitrate: true,
                            fec: request.fec,
                        }))?;
                    }
                }
            }
        }
        for (id, track) in &mut tracks {
            let previous_capture = track.capture.name();
            let capture_start = Instant::now();
            let mut frame = match track.capture.frame() {
                Ok(f) => f,
                Err(e) => {
                    track.capture_failures += 1;
                    ensure!(
                        track.capture_failures < request.fps.max(10),
                        "capture {} failed repeatedly: {e:#}",
                        track.source.title
                    );
                    if std::env::var_os("IROH_VIEW_TRACE").is_some() {
                        eprintln!("capture {id}: {e:#}");
                    }
                    refresh = Instant::now() - Duration::from_secs(1);
                    continue;
                }
            };
            track.capture_failures = 0;
            track.capture_time.record(capture_start.elapsed());
            let encode_start = Instant::now();
            if frame.format() == ffmpeg_next::format::Pixel::DRM_PRIME {
                frame = match track.encoder.prepare_capture(&frame) {
                    Ok(gpu) => gpu,
                    Err(e) => {
                        track.capture.disable_gpu(&e);
                        track.capture.frame()?
                    }
                };
            }
            if previous_capture != track.capture.name() {
                tx.blocking_send(Output::Control(ServerMessage::Encoder {
                    source: *id,
                    name: track.encoder.name.clone(),
                    capture: track.capture.name().into(),
                    qp: track.encoder.qp,
                    adaptive_bitrate: request.adaptive_bitrate,
                    fec: request.fec,
                }))?;
            }
            let packets = track.encoder.encode(frame, track.key)?;
            track.encode_time.record(encode_start.elapsed());
            if std::env::var_os("IROH_VIEW_TRACE").is_some()
                && sequences.get(id).copied().unwrap_or(0) < 3
            {
                eprintln!("encoded {id}: {} packets", packets.len());
            }
            track.key = false;
            for (key, data) in packets {
                let sequence = sequences.entry(*id).or_default();
                *sequence += 1;
                let frame = MediaFrame {
                    source: *id,
                    sequence: *sequence,
                    key,
                    data,
                };
                if tx.try_send(Output::Frame(frame, capture_start)).is_err() {
                    track.key = true;
                    track.producer_drops += 1;
                }
            }
        }
        if request.profile && measured.elapsed() >= Duration::from_secs(1) {
            let metrics = tracks
                .iter()
                .map(|(id, t)| crate::metrics::HostTiming {
                    source: *id,
                    congestion: String::new(),
                    gpu_conversion: t.encoder.gpu_conversion(),
                    qp: t.encoder.qp,
                    low_power: t.encoder.low_power,
                    bitrate_kbps: t.encoder.qp.is_none().then_some(t.encoder.bitrate),
                    capture_backend: t.capture.name().into(),
                    capture: t.capture_time.summary(),
                    encode: t.encode_time.summary(),
                    producer_drops: t.producer_drops,
                    color_convert: t.encoder.color_convert.summary(),
                    hw_upload: t.encoder.hw_upload.summary(),
                    hw_import: t.encoder.hw_import.summary(),
                    encode_submit: t.encoder.submit.summary(),
                    encode_receive: t.encoder.receive.summary(),
                    capture_to_send: Default::default(),
                    datagram_enqueue: Default::default(),
                    expired_frames: 0,
                    send_timeouts: 0,
                    dependent_drops: 0,
                })
                .collect();
            let _ = tx.try_send(Output::Control(ServerMessage::Performance(metrics)));
            measured = Instant::now();
        }
        std::thread::sleep(period.saturating_sub(start.elapsed()));
    }
    Ok(())
}

async fn serve(conn: Connection) -> Result<()> {
    let _connection = ConnectionGuard(conn.clone());
    let (mut send, mut recv) =
        tokio::time::timeout(Duration::from_secs(10), conn.accept_bi()).await??;
    let first = tokio::time::timeout(
        Duration::from_secs(10),
        read_message::<_, ClientMessage>(&mut recv),
    )
    .await??;
    let request = match first {
        ClientMessage::List => {
            let sources = tokio::task::spawn_blocking(|| x11::Display::open()?.sources()).await??;
            write_message(&mut send, &ServerMessage::Sources(sources)).await?;
            send.finish()?;
            let _ = tokio::time::timeout(Duration::from_secs(3), send.stopped()).await;
            return Ok(());
        }
        ClientMessage::Subscribe(request) => request,
        _ => anyhow::bail!("expected list or subscribe"),
    };
    request.validate()?;
    let client = conn.remote_id();
    eprintln!(
        "Viewer authenticated: {client}; selection={:?}; audio={}; input={}; adaptive bitrate={}; FEC={} percent",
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
    let adaptive = request.adaptive_bitrate;
    let requested_bitrate = request.bitrate;
    let audio_requested = request.audio;
    let fec = request.fec;
    let stop = Arc::new(AtomicBool::new(false));
    let _stop = Stop(stop.clone());
    let (tx, mut rx) = mpsc::channel(8);
    let (commands, command_rx) = std::sync::mpsc::sync_channel(256);
    let input_tx = if request.input {
        let (input_tx, input_rx) = std::sync::mpsc::sync_channel(256);
        let stop = stop.clone();
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("remote-input".into())
            .spawn(move || {
                if let Err(e) = input(input_rx, stop) {
                    let _ = tx.blocking_send(Output::Control(ServerMessage::Error(format!(
                        "input: {e:#}"
                    ))));
                }
            })?;
        Some(input_tx)
    } else {
        None
    };
    if request.audio {
        let tx = tx.clone();
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("audio-capture".into())
            .spawn(move || {
                let result: Result<()> = (|| {
                    let mut audio = audio::Capture::new()?;
                    while !stop.load(Ordering::Relaxed) {
                        let captured = Instant::now();
                        let frame = audio.frame()?;
                        let _ = tx.try_send(Output::Frame(frame, captured));
                    }
                    Ok(())
                })();
                if let Err(e) = result {
                    let _ = tx.blocking_send(Output::Control(ServerMessage::Error(format!(
                        "audio: {e:#}"
                    ))));
                }
            })?;
    }
    let worker_stop = stop.clone();
    let capture_input = input_tx.clone();
    std::thread::Builder::new()
        .name("video-capture".into())
        .spawn(move || {
            if let Err(e) = capture(request, tx.clone(), command_rx, worker_stop, capture_input) {
                let _ = tx.blocking_send(Output::Control(ServerMessage::Error(format!(
                    "capture: {e:#}"
                ))));
            }
        })?;
    let (control_tx, mut control_rx) = mpsc::channel(32);
    let reader = ReaderGuard(tokio::spawn(async move {
        while let Ok(message) = read_message::<_, ClientMessage>(&mut recv).await {
            // Input must not wait for capture, encoding, or a congested media send.
            if let ClientMessage::Input(event) = message {
                if let Some(input) = &input_tx
                    && input.try_send(InputCommand::Event(event)).is_err()
                {
                    break;
                }
                continue;
            }
            if control_tx.send(message).await.is_err() {
                break;
            }
        }
    }));
    let mut delivery: HashMap<u64, Delivery> = HashMap::new();
    let mut active_tracks = 0;
    let mut path_id = None;
    let mut controller = None;
    if adaptive && let Some(path) = conn.paths().iter().find(|p| p.is_selected()) {
        path_id = Some(path.id());
        controller = Some(crate::rate::Controller::new(requested_bitrate, path.rtt()));
    }
    let mut sampled = Instant::now();
    let mut sent_bytes = conn.stats().udp_tx.bytes;
    let mut previous_timeouts = 0;
    let mut timeout_count = 0;
    let mut rate_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    rate_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = rate_tick.tick(), if adaptive => {
                let now = Instant::now();
                let bytes = conn.stats().udp_tx.bytes;
                let transmitted = ((bytes.saturating_sub(sent_bytes) as f64 * 8.0 / sampled.elapsed().as_secs_f64() / 1000.0) as u64).min(u32::MAX as u64) as u32;
                if let Some(path) = conn.paths().iter().find(|p| p.is_selected()) {
                    let control = controller.get_or_insert_with(|| crate::rate::Controller::new(requested_bitrate, path.rtt()));
                    if path_id != Some(path.id()) { control.reset_path(path.rtt()); path_id = Some(path.id()); }
                    let video_budget = (u64::from(transmitted) * 100 / (100 + u64::from(fec))) as u32;
                    if let Some(bitrate) = control.sample(path.rtt(), video_budget, timeout_count > previous_timeouts, active_tracks, audio_requested) {
                        commands.try_send(CaptureCommand::Bitrate(bitrate)).context("capture command queue unavailable")?;
                        eprintln!("adjusting video bitrate to {bitrate} kbit/s per track; RTT {:.1} ms, sent {transmitted} kbit/s, backpressure {}", path.rtt().as_secs_f64() * 1000.0, timeout_count > previous_timeouts);
                    }
                }
                sampled = now;
                sent_bytes = bytes;
                previous_timeouts = timeout_count;
            }
            message = control_rx.recv() => {
                let Some(message) = message else { break };
                if matches!(message, ClientMessage::Stop) { break; }
                if let ClientMessage::Keyframe(source) = message {
                    commands.try_send(CaptureCommand::Keyframe(source)).context("capture command queue unavailable")?;
                }
            }
            output = rx.recv() => {
                let Some(output) = output else { break };
                match output {
                    Output::Control(mut message) => {
                        match &mut message {
                            ServerMessage::Sources(sources) => {
                                active_tracks = sources.len();
                                if sources.is_empty() {
                                    eprintln!("Viewer {client}: waiting for a matching mapped source; no video to send yet.");
                                }
                                delivery.retain(|id, _| *id == 0 || sources.iter().any(|s| s.id == *id));
                            }
                            ServerMessage::Encoder { source, name, capture, .. } => {
                                eprintln!("Viewer {client}: source 0x{source:x} uses {name}; capture={capture}");
                            }
                            ServerMessage::Error(error) => {
                                eprintln!("Viewer {client}: stream error: {error}");
                            }
                            ServerMessage::Performance(metrics) => {
                                for timing in metrics {
                                    timing.congestion = congestion.into();
                                    if let Some(sent) = delivery.get(&timing.source) {
                                        timing.capture_to_send = sent.capture_to_send.summary();
                                        timing.datagram_enqueue = sent.enqueue.summary();
                                        timing.expired_frames = sent.expired;
                                        timing.send_timeouts = sent.timeouts;
                                        timing.dependent_drops = sent.dependent;
                                    }
                                }
                            }
                        }
                        write_message(&mut send, &message).await?;
                    }
                    Output::Frame(frame, captured) => {
                        let state = delivery.entry(frame.source).or_default();
                        let now = Instant::now();
                        let Some(deadline) = state.deadline(&frame, captured, now) else {
                            if state.request_recovery(frame.source, now) {
                                let _ = commands.try_send(CaptureCommand::Keyframe(frame.source));
                            }
                            continue;
                        };
                        let mtu = conn.max_datagram_size().context("peer does not support datagrams")?;
                        let packets = if frame.source == 0 || fec == 0 { fragments(&frame, mtu)? } else { fragments_with_fec(&frame, mtu, fec)? };
                        let mut complete = true;
                        let mut backpressure = false;
                        for packet in packets {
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
                                if frame.source == 0 {
                                    eprintln!("Viewer {client}: audio started; first Opus packet submitted to Iroh.");
                                } else {
                                    eprintln!("Viewer {client}: video started for source 0x{:x}; first encoded frame submitted to Iroh. Viewer display is not confirmed by this message.", frame.source);
                                }
                            }
                        } else {
                            state.timeouts += 1;
                            if backpressure { timeout_count += 1; }
                            state.waiting = frame.source != 0;
                            if state.request_recovery(frame.source, Instant::now()) {
                                let _ = commands.try_send(CaptureCommand::Keyframe(frame.source));
                            }
                        }
                    }
                }
            }
        }
    }
    drop(reader);
    eprintln!("Viewer {client}: stream ended.");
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
        let mut frame = MediaFrame {
            source: 1,
            sequence: 1,
            key: false,
            data: vec![1],
        };
        assert_eq!(
            state.deadline(&frame, captured, captured + Duration::from_millis(40)),
            Some(captured + MAX_FRAME_AGE)
        );
        let now = captured + MAX_FRAME_AGE;
        assert!(state.deadline(&frame, captured, now).is_none());
        assert!(state.request_recovery(1, now));
        assert!(!state.request_recovery(1, now));
        assert!(state.deadline(&frame, now, now).is_none());
        frame.key = true;
        assert!(state.deadline(&frame, now, now).is_some());
        state.delivered(true);
        frame.key = false;
        assert!(state.deadline(&frame, now, now).is_some());
        assert_eq!((state.expired, state.dependent), (1, 1));
    }

    #[test]
    fn expired_audio_does_not_request_a_video_keyframe() {
        let captured = Instant::now();
        let now = captured + MAX_FRAME_AGE;
        let mut state = Delivery::default();
        let frame = MediaFrame {
            source: 0,
            sequence: 1,
            key: true,
            data: vec![1],
        };
        assert!(state.deadline(&frame, captured, now).is_none());
        assert!(!state.request_recovery(0, now));
        assert!(state.deadline(&frame, now, now).is_some());
    }
}
