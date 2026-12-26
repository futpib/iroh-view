use crate::protocol::{MediaChannel, MediaFrame};
use anyhow::Result;
#[cfg(unix)]
use anyhow::{Context as _, bail, ensure};
#[cfg(unix)]
use libpulse_binding::{
    context::{Context, FlagSet, State as ContextState},
    def::{BufferAttr, INVALID_INDEX},
    mainloop::standard::{IterateResult, Mainloop},
    operation::State as OperationState,
    sample::{Format, Spec},
    stream::Direction,
};
#[cfg(unix)]
use libpulse_simple_binding::Simple;
#[cfg(unix)]
use std::{
    cell::Cell,
    rc::Rc,
    sync::atomic::AtomicU64,
    time::Instant,
};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

#[cfg(windows)]
pub use crate::win32_audio::{Capture, MicCapture, Playback, VirtualMic};

/// Peak PCM amplitude (out of 32768) at or below which a 10 ms desktop-monitor frame is treated
/// as silent. 2 LSB (~-84 dBFS) ignores digital zeros and 16-bit mixer dither without clipping
/// quiet audio.
pub const SILENCE_PEAK_THRESHOLD: u16 = 2;

/// Peak PCM amplitude (out of 32768) at or below which a 10 ms microphone frame is treated as
/// silent. 8 LSB (~-72 dBFS) suppresses digital silence and hardware-muted mics without clipping
/// soft speech.
pub const MIC_SILENCE_PEAK_THRESHOLD: u16 = 8;

/// Number of consecutive 10 ms silent frames (500 ms) to keep encoding and transmitting after
/// audio stops before suppressing transmission. Preserves brief pauses/fades, lets Opus encoder
/// and decoder states decay to zero, and flushes the receiver's playback buffer with clean
/// silence.
pub const HANGOVER_FRAMES: u32 = 50;

/// How long a playback thread waits after the last received audio packet before flushing its
/// PulseAudio buffer, resetting the Opus decoder, and sleeping without timer wakeups.
pub const PLAYBACK_IDLE_TIMEOUT: Duration = Duration::from_millis(250);

#[cfg(unix)]
static VIRTUAL_MIC_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Hard wire-level gate ensuring viewer microphone datagrams can never be transmitted to the host
/// unless opt-in microphone forwarding is currently enabled for this session.
#[derive(Debug, Default)]
pub struct MicSendGate {
    enabled: AtomicBool,
}

impl MicSendGate {
    pub fn new() -> Self {
        Self {
            enabled: AtomicBool::new(false),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    /// Silence has persisted past hangover; skip Opus encoding and network transmission.
    Suppress,
    /// Encode and transmit this frame. `resumed` is true on the first active frame after one or
    /// more suppressed frames so the encoder can reset its state cleanly.
    Emit { resumed: bool },
}

#[derive(Debug, Clone)]
pub struct SilenceGate {
    enabled: bool,
    threshold: u16,
    hangover_frames: u32,
    hangover_remaining: u32,
    active: bool,
}

impl SilenceGate {
    pub fn new(enabled: bool) -> Self {
        Self::with_params(enabled, SILENCE_PEAK_THRESHOLD, HANGOVER_FRAMES)
    }

    pub fn from_env() -> Self {
        Self::new(audio_idle_skip_enabled())
    }

    pub fn for_mic_from_env() -> Self {
        Self::with_params(
            audio_idle_skip_enabled(),
            MIC_SILENCE_PEAK_THRESHOLD,
            HANGOVER_FRAMES,
        )
    }

    pub fn with_params(enabled: bool, threshold: u16, hangover_frames: u32) -> Self {
        Self {
            enabled,
            threshold,
            hangover_frames,
            hangover_remaining: 0,
            active: false,
        }
    }

    pub fn observe(&mut self, peak: u16) -> GateDecision {
        if !self.enabled {
            return GateDecision::Emit { resumed: false };
        }
        if peak > self.threshold {
            let resumed = !self.active;
            self.active = true;
            self.hangover_remaining = self.hangover_frames;
            return GateDecision::Emit { resumed };
        }
        if self.hangover_remaining > 0 {
            self.hangover_remaining -= 1;
            return GateDecision::Emit { resumed: false };
        }
        self.active = false;
        GateDecision::Suppress
    }
}

fn audio_idle_skip_enabled() -> bool {
    match std::env::var("IROH_VIEW_AUDIO_IDLE_SKIP") {
        Ok(v) => v != "0",
        Err(_) => std::env::var("IROH_VIEW_IDLE_SKIP").as_deref() != Ok("0"),
    }
}

#[cfg(unix)]
fn stream(direction: Direction) -> Result<Simple> {
    let source =
        std::env::var("IROH_VIEW_AUDIO_SOURCE").unwrap_or_else(|_| "@DEFAULT_MONITOR@".into());
    let spec = Spec {
        format: Format::S16NE,
        channels: 2,
        rate: 48000,
    };
    let buffer = BufferAttr {
        maxlength: 19200,
        tlength: 3840,
        prebuf: 3840,
        minreq: 1920,
        fragsize: 1920,
    };
    Ok(Simple::new(
        None,
        "iroh-view",
        direction,
        if direction == Direction::Record {
            Some(&source)
        } else {
            None
        },
        "desktop audio",
        &spec,
        None,
        Some(&buffer),
    )?)
}

#[cfg(unix)]
fn mono_stream(direction: Direction, device: Option<&str>, desc: &str) -> Result<Simple> {
    let spec = Spec {
        format: Format::S16NE,
        channels: 1,
        rate: 48000,
    };
    // 10 ms mono @ 48 kHz S16NE = 480 samples = 960 bytes; 20 ms prebuf = 1920 bytes.
    let buffer = BufferAttr {
        maxlength: 9600,
        tlength: 1920,
        prebuf: 1920,
        minreq: 960,
        fragsize: 960,
    };
    Ok(Simple::new(
        None,
        "iroh-view",
        direction,
        device,
        desc,
        &spec,
        None,
        Some(&buffer),
    )?)
}

pub(crate) struct AudioEncoder {
    encoder: opus::Encoder,
    gate: SilenceGate,
    sequence: u64,
}

impl AudioEncoder {
    pub(crate) fn new(channels: opus::Channels, gate: SilenceGate) -> Result<Self> {
        Ok(Self {
            encoder: opus::Encoder::new(48000, channels, opus::Application::LowDelay)?,
            gate,
            sequence: 0,
        })
    }

    pub(crate) fn encode_pcm(&mut self, pcm: &[i16], peak: u16) -> Result<Option<MediaFrame>> {
        let resumed = match self.gate.observe(peak) {
            GateDecision::Suppress => return Ok(None),
            GateDecision::Emit { resumed } => resumed,
        };
        if resumed {
            let _ = self.encoder.reset_state();
        }
        let data = self.encoder.encode_vec(pcm, 1200)?;
        self.sequence += 1;
        Ok(Some(MediaFrame {
            channel: MediaChannel::Audio,
            sequence: self.sequence,
            key: true,
            data,
        }))
    }
}

#[cfg(unix)]
pub struct Capture {
    stream: Simple,
    encoder: AudioEncoder,
    bytes: [u8; 1920],
    pcm: [i16; 960],
}

#[cfg(unix)]
impl Capture {
    pub fn new() -> Result<Self> {
        Ok(Self {
            stream: stream(Direction::Record)?,
            encoder: AudioEncoder::new(opus::Channels::Stereo, SilenceGate::from_env())?,
            bytes: [0u8; 1920],
            pcm: [0i16; 960],
        })
    }

    /// Read one 10 ms stereo PCM chunk from the host desktop monitor. Returns `Ok(None)` when
    /// silence suppression is active so no Opus encoding or network traffic occurs while idle.
    pub fn frame(&mut self) -> Result<Option<MediaFrame>> {
        self.stream.read(&mut self.bytes)?;
        let mut peak: u16 = 0;
        for (dst, chunk) in self.pcm.iter_mut().zip(self.bytes.chunks_exact(2)) {
            let sample = i16::from_ne_bytes([chunk[0], chunk[1]]);
            *dst = sample;
            peak = peak.max(sample.unsigned_abs());
        }
        self.encoder.encode_pcm(&self.pcm, peak)
    }
}

#[cfg(unix)]
pub struct Playback {
    stream: Simple,
    decoder: opus::Decoder,
    pcm: [i16; 1920],
}

#[cfg(unix)]
impl Playback {
    pub fn new() -> Result<Self> {
        Ok(Self {
            stream: stream(Direction::Playback)?,
            decoder: opus::Decoder::new(48000, opus::Channels::Stereo)?,
            pcm: [0i16; 1920],
        })
    }

    pub fn play(&mut self, frame: &MediaFrame) -> Result<()> {
        let n = self.decoder.decode(&frame.data, &mut self.pcm, false)?;
        let sample_count = (n * 2).min(self.pcm.len());
        // SAFETY: `i16` has no padding bits and `Format::S16NE` matches native endianness.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                self.pcm.as_ptr().cast::<u8>(),
                sample_count * std::mem::size_of::<i16>(),
            )
        };
        self.stream.write(bytes)?;
        Ok(())
    }

    /// Flush any leftover buffered tail and reset Opus decoder state when the host enters silence
    /// suppression, so playback resumes cleanly with fresh prebuffering on the next sound.
    pub fn on_idle(&mut self) {
        let _ = self.stream.flush();
        let _ = self.decoder.reset_state();
    }
}

/// Opt-in viewer-side microphone capture (mono 48 kHz Opus, 10 ms frames with silence suppression).
/// Only constructed when the user explicitly opts in during a session; dropping it immediately
/// closes the PulseAudio/PipeWire capture stream.
#[cfg(unix)]
pub struct MicCapture {
    stream: Simple,
    encoder: AudioEncoder,
    bytes: [u8; 960],
    pcm: [i16; 480],
}

#[cfg(unix)]
impl MicCapture {
    pub fn new() -> Result<Self> {
        let source = std::env::var("IROH_VIEW_MIC_SOURCE")
            .ok()
            .filter(|v| !v.is_empty());
        Ok(Self {
            stream: mono_stream(Direction::Record, source.as_deref(), "viewer microphone")?,
            encoder: AudioEncoder::new(opus::Channels::Mono, SilenceGate::for_mic_from_env())?,
            bytes: [0u8; 960],
            pcm: [0i16; 480],
        })
    }

    /// Read one 10 ms mono PCM chunk from the viewer microphone. Returns `Ok(None)` when silent.
    pub fn frame(&mut self) -> Result<Option<MediaFrame>> {
        self.stream.read(&mut self.bytes)?;
        let mut peak: u16 = 0;
        for (dst, chunk) in self.pcm.iter_mut().zip(self.bytes.chunks_exact(2)) {
            let sample = i16::from_ne_bytes([chunk[0], chunk[1]]);
            *dst = sample;
            peak = peak.max(sample.unsigned_abs());
        }
        self.encoder.encode_pcm(&self.pcm, peak)
    }
}

#[cfg(unix)]
fn pulse_connect(name: &str) -> Result<(Mainloop, Context)> {
    let mut mainloop = Mainloop::new().context("failed to initialize PulseAudio mainloop")?;
    let mut context =
        Context::new(&mainloop, name).context("failed to create PulseAudio context")?;
    context
        .connect(None, FlagSet::NOFLAGS, None)
        .context("failed to connect to PulseAudio/PipeWire server")?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match mainloop.iterate(true) {
            IterateResult::Success(_) => (),
            IterateResult::Quit(_) | IterateResult::Err(_) => {
                bail!("PulseAudio mainloop error while connecting");
            }
        }
        match context.get_state() {
            ContextState::Ready => return Ok((mainloop, context)),
            ContextState::Failed | ContextState::Terminated => {
                bail!("PulseAudio/PipeWire connection failed");
            }
            _ => {
                ensure!(
                    Instant::now() < deadline,
                    "timed out connecting to PulseAudio/PipeWire"
                );
            }
        }
    }
}

#[cfg(unix)]
fn pulse_load_module(
    mainloop: &mut Mainloop,
    context: &mut Context,
    module_name: &str,
    argument: &str,
) -> Result<u32> {
    let result = Rc::new(Cell::new(None));
    let result_cb = result.clone();
    let op = context.introspect().load_module(module_name, argument, move |idx| {
        result_cb.set(Some(idx));
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while op.get_state() == OperationState::Running {
        match mainloop.iterate(true) {
            IterateResult::Success(_) => (),
            IterateResult::Quit(_) | IterateResult::Err(_) => {
                bail!("PulseAudio mainloop error loading {module_name}");
            }
        }
        ensure!(
            Instant::now() < deadline,
            "timed out loading PulseAudio module {module_name}"
        );
    }
    match result.get() {
        Some(idx) if idx != INVALID_INDEX => Ok(idx),
        _ => bail!("PulseAudio rejected module {module_name}"),
    }
}

#[cfg(unix)]
fn pulse_unload_modules(modules: &[u32]) {
    if modules.is_empty() {
        return;
    }
    let Ok((mut mainloop, mut context)) = pulse_connect("iroh-view-mic-cleanup") else {
        return;
    };
    for &idx in modules.iter().rev() {
        let op = context.introspect().unload_module(idx, |_| {});
        let deadline = Instant::now() + Duration::from_secs(2);
        while op.get_state() == OperationState::Running && Instant::now() < deadline {
            if !mainloop.iterate(true).is_success() {
                break;
            }
        }
    }
    context.disconnect();
}

/// Host-side virtual microphone backed by PulseAudio/PipeWire `module-null-sink` +
/// `module-remap-source`. Decodes incoming mono Opus packets from an opted-in viewer and feeds
/// them into the virtual microphone source; unloading happens automatically on drop.
#[cfg(unix)]
pub struct VirtualMic {
    stream: Option<Simple>,
    decoder: opus::Decoder,
    pcm: [i16; 960],
    modules: Vec<u32>,
    source_name: String,
    description: String,
}

#[cfg(unix)]
impl VirtualMic {
    pub fn new() -> Result<Self> {
        let pid = std::process::id();
        let instance = VIRTUAL_MIC_COUNTER.fetch_add(1, Ordering::Relaxed);
        let sink_name = format!("iroh_view_mic_sink_{pid}_{instance}");
        let remap_name = format!("iroh_view_mic_{pid}_{instance}");
        let description = "IrohView Microphone".to_owned();

        let (mut mainloop, mut context) = pulse_connect("iroh-view-mic-setup")?;
        let sink_arg = format!(
            "sink_name={sink_name} rate=48000 channels=1 sink_properties=device.description=IrohView_Mic_Sink"
        );
        let sink_mod = pulse_load_module(&mut mainloop, &mut context, "module-null-sink", &sink_arg)
            .context("cannot create virtual microphone sink")?;
        let mut modules = vec![sink_mod];

        // Expose a real non-monitor source (`IrohView Microphone`) so browsers and conferencing
        // apps list it as a normal microphone; fall back to the sink monitor if remap fails.
        let remap_arg = format!(
            "master={sink_name}.monitor source_name={remap_name} channels=1 source_properties=device.description=IrohView_Microphone"
        );
        let source_name = match pulse_load_module(
            &mut mainloop,
            &mut context,
            "module-remap-source",
            &remap_arg,
        ) {
            Ok(remap_mod) => {
                modules.push(remap_mod);
                remap_name
            }
            Err(_) => format!("{sink_name}.monitor"),
        };
        context.disconnect();

        let stream = match mono_stream(Direction::Playback, Some(&sink_name), "IrohView Microphone")
        {
            Ok(s) => s,
            Err(e) => {
                pulse_unload_modules(&modules);
                return Err(e.context("cannot open playback stream to virtual microphone sink"));
            }
        };
        let decoder = match opus::Decoder::new(48000, opus::Channels::Mono) {
            Ok(d) => d,
            Err(e) => {
                drop(stream);
                pulse_unload_modules(&modules);
                return Err(e.into());
            }
        };

        Ok(Self {
            stream: Some(stream),
            decoder,
            pcm: [0i16; 960],
            modules,
            source_name,
            description,
        })
    }

    pub fn source_name(&self) -> &str {
        &self.source_name
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn play(&mut self, frame: &MediaFrame) -> Result<()> {
        let n = self.decoder.decode(&frame.data, &mut self.pcm, false)?;
        let sample_count = n.min(self.pcm.len());
        // SAFETY: `i16` has no padding bits and `Format::S16NE` matches native endianness.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                self.pcm.as_ptr().cast::<u8>(),
                sample_count * std::mem::size_of::<i16>(),
            )
        };
        if let Some(stream) = &self.stream {
            stream.write(bytes)?;
        }
        Ok(())
    }

    pub fn on_idle(&mut self) {
        if let Some(stream) = &self.stream {
            let _ = stream.flush();
        }
        let _ = self.decoder.reset_state();
    }
}

#[cfg(unix)]
impl Drop for VirtualMic {
    fn drop(&mut self) {
        // Close the playback stream first so PulseAudio/PipeWire unloads the sink cleanly.
        drop(self.stream.take());
        pulse_unload_modules(&self.modules);
    }
}

/// Known Windows virtual audio cable render endpoint names (lowercase substrings) that route
/// playback into a paired virtual recording device without ever playing over physical speakers.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const KNOWN_VIRTUAL_MIC_RENDER_NAMES: &[&str] = &[
    "cable input",
    "vb-audio virtual cable",
    "voicemeeter input",
    "voicemeeter aux input",
    "voicemeeter vaio",
    "line 1 (virtual audio cable)",
    "virtual audio cable",
    "steam streaming microphone",
];

/// Pick the target render endpoint index for a Windows virtual microphone cable from
/// `(id, friendly_name)` pairs.
///
/// - When `requested` (`IROH_VIEW_VIRTUAL_MIC_DEVICE`) is set, matches exact ID/name first, then
///   case-insensitive substring, and errors if not found (never silently falling back to speakers).
/// - When `requested` is `None`, auto-detects a known virtual audio cable render endpoint.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn select_virtual_mic_endpoint(
    endpoints: &[(String, String)],
    requested: Option<&str>,
) -> Result<usize> {
    if let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        let q = raw.to_ascii_lowercase();
        if let Some(idx) = endpoints
            .iter()
            .position(|(id, name)| id.eq_ignore_ascii_case(raw) || name.eq_ignore_ascii_case(raw))
        {
            return Ok(idx);
        }
        if let Some(idx) = endpoints.iter().position(|(id, name)| {
            name.to_ascii_lowercase().contains(&q) || id.to_ascii_lowercase().contains(&q)
        }) {
            return Ok(idx);
        }
        let available: Vec<&str> = endpoints.iter().map(|(_, n)| n.as_str()).collect();
        anyhow::bail!(
            "virtual microphone device '{raw}' not found among active Windows render endpoints: [{}]",
            available.join(", ")
        );
    }

    for pattern in KNOWN_VIRTUAL_MIC_RENDER_NAMES {
        // Prefer standard 2ch/mono virtual cable inputs over specialty 16-channel endpoints
        // (e.g. VB-Cable Pack 45 exposes both `Speakers (VB-Audio Virtual Cable)` and
        // `CABLE In 16 Ch (VB-Audio Virtual Cable)`).
        if let Some(idx) = endpoints.iter().position(|(_, name)| {
            let lower = name.to_ascii_lowercase();
            lower.contains(pattern) && !lower.contains("16 ch") && !lower.contains("16ch")
        }) {
            return Ok(idx);
        }
    }
    for pattern in KNOWN_VIRTUAL_MIC_RENDER_NAMES {
        if let Some(idx) = endpoints
            .iter()
            .position(|(_, name)| name.to_ascii_lowercase().contains(pattern))
        {
            return Ok(idx);
        }
    }

    anyhow::bail!(
        "virtual microphone on Windows requires a virtual audio cable (e.g. VB-Cable) \
         or IROH_VIEW_VIRTUAL_MIC_DEVICE"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_virtual_mic_endpoint_auto_detects_cable_and_never_falls_back_to_speakers() {
        let speakers_only = vec![
            (
                "{0.0.0.00000000}.{1111}".into(),
                "Speakers (High Definition Audio Device)".into(),
            ),
            (
                "{0.0.0.00000000}.{2222}".into(),
                "Headphones (USB Audio)".into(),
            ),
        ];
        assert!(
            select_virtual_mic_endpoint(&speakers_only, None).is_err(),
            "must never auto-select physical speakers for virtual mic"
        );

        let with_cable = vec![
            (
                "{0.0.0.00000000}.{1111}".into(),
                "Speakers (High Definition Audio Device)".into(),
            ),
            (
                "{0.0.0.00000000}.{3333}".into(),
                "CABLE Input (VB-Audio Virtual Cable)".into(),
            ),
        ];
        assert_eq!(select_virtual_mic_endpoint(&with_cable, None).unwrap(), 1);
        assert_eq!(
            select_virtual_mic_endpoint(&with_cable, Some("vb-audio")).unwrap(),
            1
        );
        assert_eq!(
            select_virtual_mic_endpoint(&with_cable, Some("{0.0.0.00000000}.{3333}")).unwrap(),
            1
        );
        assert!(select_virtual_mic_endpoint(&with_cable, Some("NonExistent")).is_err());

        // VB-Cable Pack 45 exposes both 16-ch and standard stereo endpoints; prefer the standard one.
        let vbcable45 = vec![
            (
                "{0.0.0.00000000}.{1111}".into(),
                "Speakers (High Definition Audio Device)".into(),
            ),
            (
                "{0.0.0.00000000}.{4444}".into(),
                "CABLE In 16 Ch (VB-Audio Virtual Cable)".into(),
            ),
            (
                "{0.0.0.00000000}.{5555}".into(),
                "Speakers (VB-Audio Virtual Cable)".into(),
            ),
        ];
        assert_eq!(select_virtual_mic_endpoint(&vbcable45, None).unwrap(), 2);
    }

    fn peak_of(pcm: &[i16]) -> u16 {
        pcm.iter().fold(0u16, |acc, &s| acc.max(s.unsigned_abs()))
    }

    #[test]
    fn mic_send_gate_defaults_off_and_toggles_cleanly() {
        let gate = MicSendGate::new();
        assert!(!gate.is_enabled(), "viewer mic gate must default to OFF");
        gate.set_enabled(true);
        assert!(gate.is_enabled());
        gate.set_enabled(false);
        assert!(!gate.is_enabled());
    }

    #[test]
    fn silence_gate_suppresses_initial_silence_and_dither() {
        let mut gate = SilenceGate::new(true);
        for peak in [0, 1, SILENCE_PEAK_THRESHOLD] {
            assert_eq!(gate.observe(peak), GateDecision::Suppress);
        }
    }

    #[test]
    fn silence_gate_wakes_immediately_holds_hangover_then_suppresses() {
        let mut gate = SilenceGate::with_params(true, 2, 3);
        assert_eq!(gate.observe(0), GateDecision::Suppress);

        // First active frame wakes immediately and flags resumption.
        assert_eq!(gate.observe(3), GateDecision::Emit { resumed: true });
        // Subsequent active frames do not flag resumption.
        assert_eq!(
            gate.observe(i16::MIN.unsigned_abs()),
            GateDecision::Emit { resumed: false }
        );

        // Exactly `hangover_frames` silent tail frames are emitted.
        assert_eq!(gate.observe(0), GateDecision::Emit { resumed: false });
        assert_eq!(gate.observe(1), GateDecision::Emit { resumed: false });
        assert_eq!(gate.observe(2), GateDecision::Emit { resumed: false });

        // Next silent frame transitions to suppressed.
        assert_eq!(gate.observe(0), GateDecision::Suppress);
        assert_eq!(gate.observe(0), GateDecision::Suppress);

        // Next sound wakes cleanly with `resumed: true`.
        assert_eq!(gate.observe(500), GateDecision::Emit { resumed: true });
    }

    #[test]
    fn silence_gate_does_not_reset_when_sound_returns_before_suppression() {
        let mut gate = SilenceGate::with_params(true, 2, 2);
        assert_eq!(gate.observe(100), GateDecision::Emit { resumed: true });
        assert_eq!(gate.observe(0), GateDecision::Emit { resumed: false });
        assert_eq!(gate.observe(0), GateDecision::Emit { resumed: false });
        // Hangover counter is now 0, but no frame was suppressed yet; resuming must not reset.
        assert_eq!(gate.observe(100), GateDecision::Emit { resumed: false });
        // Full hangover is re-armed.
        assert_eq!(gate.observe(0), GateDecision::Emit { resumed: false });
        assert_eq!(gate.observe(0), GateDecision::Emit { resumed: false });
        assert_eq!(gate.observe(0), GateDecision::Suppress);
    }

    #[test]
    fn disabled_silence_gate_always_emits() {
        let mut gate = SilenceGate::new(false);
        assert_eq!(gate.observe(0), GateDecision::Emit { resumed: false });
        assert_eq!(gate.observe(0), GateDecision::Emit { resumed: false });
        assert_eq!(gate.observe(1000), GateDecision::Emit { resumed: false });
    }

    #[test]
    fn opus_roundtrip_suppresses_silence_and_resumes_cleanly() {
        let mut enc = AudioEncoder::new(
            opus::Channels::Stereo,
            SilenceGate::with_params(true, 2, 4),
        )
        .unwrap();
        let mut dec = opus::Decoder::new(48000, opus::Channels::Stereo).unwrap();
        let mut out = [0i16; 1920];
        let silence = [0i16; 960];

        // Leading silence emits nothing.
        for _ in 0..10 {
            assert!(enc.encode_pcm(&silence, 0).unwrap().is_none());
        }

        // Generate a 440 Hz stereo sine wave (10 ms = 480 stereo samples).
        let mut tone = [0i16; 960];
        for i in 0..480 {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48000.0;
            let sample = (phase.sin() * 12000.0) as i16;
            tone[i * 2] = sample;
            tone[i * 2 + 1] = sample;
        }
        let tone_peak = peak_of(&tone);

        // Active tone produces contiguous packets that decode with strong signal.
        let mut last_seq = 0;
        for _ in 0..5 {
            let frame = enc.encode_pcm(&tone, tone_peak).unwrap().unwrap();
            assert_eq!(frame.sequence, last_seq + 1);
            last_seq = frame.sequence;
            let n = dec.decode(&frame.data, &mut out, false).unwrap();
            assert_eq!(n, 480);
        }

        // 4 hangover silent frames emit, then silence is suppressed.
        for _ in 0..4 {
            let frame = enc.encode_pcm(&silence, 0).unwrap().unwrap();
            assert_eq!(frame.sequence, last_seq + 1);
            last_seq = frame.sequence;
            dec.decode(&frame.data, &mut out, false).unwrap();
        }
        for _ in 0..20 {
            assert!(enc.encode_pcm(&silence, 0).unwrap().is_none());
        }

        // Simulate viewer idle reset, then resume tone and verify clean contiguous decoding.
        dec.reset_state().unwrap();
        let mut max_decoded = 0u16;
        for _ in 0..5 {
            let frame = enc.encode_pcm(&tone, tone_peak).unwrap().unwrap();
            assert_eq!(frame.sequence, last_seq + 1);
            last_seq = frame.sequence;
            let n = dec.decode(&frame.data, &mut out, false).unwrap();
            assert_eq!(n, 480);
            max_decoded = max_decoded.max(peak_of(&out[..n * 2]));
        }
        assert!(
            max_decoded > 5000,
            "resumed audio decoded peak too low: {max_decoded}"
        );
    }

    #[test]
    fn mono_mic_opus_roundtrip_suppresses_silence_and_resumes_cleanly() {
        let mut enc = AudioEncoder::new(
            opus::Channels::Mono,
            SilenceGate::with_params(true, MIC_SILENCE_PEAK_THRESHOLD, 4),
        )
        .unwrap();
        let mut dec = opus::Decoder::new(48000, opus::Channels::Mono).unwrap();
        let mut out = [0i16; 960];
        let silence = [0i16; 480];

        // Leading silence & noise below threshold emit nothing.
        for _ in 0..10 {
            assert!(enc.encode_pcm(&silence, MIC_SILENCE_PEAK_THRESHOLD).unwrap().is_none());
        }

        // 440 Hz mono voice-level tone (10 ms = 480 samples).
        let mut tone = [0i16; 480];
        for (i, dst) in tone.iter_mut().enumerate() {
            let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48000.0;
            *dst = (phase.sin() * 10000.0) as i16;
        }
        let tone_peak = peak_of(&tone);

        let mut last_seq = 0;
        for _ in 0..5 {
            let frame = enc.encode_pcm(&tone, tone_peak).unwrap().unwrap();
            assert_eq!(frame.channel, MediaChannel::Audio);
            assert_eq!(frame.sequence, last_seq + 1);
            last_seq = frame.sequence;
            assert_eq!(dec.decode(&frame.data, &mut out, false).unwrap(), 480);
        }
        for _ in 0..4 {
            let frame = enc.encode_pcm(&silence, 0).unwrap().unwrap();
            assert_eq!(frame.sequence, last_seq + 1);
            last_seq = frame.sequence;
            dec.decode(&frame.data, &mut out, false).unwrap();
        }
        assert!(enc.encode_pcm(&silence, 0).unwrap().is_none());

        dec.reset_state().unwrap();
        let mut max_decoded = 0u16;
        for _ in 0..5 {
            let frame = enc.encode_pcm(&tone, tone_peak).unwrap().unwrap();
            assert_eq!(frame.sequence, last_seq + 1);
            last_seq = frame.sequence;
            let n = dec.decode(&frame.data, &mut out, false).unwrap();
            assert_eq!(n, 480);
            max_decoded = max_decoded.max(peak_of(&out[..n]));
        }
        assert!(
            max_decoded > 4000,
            "resumed mono mic decoded peak too low: {max_decoded}"
        );
    }

    #[test]
    fn virtual_mic_lifecycle_creates_and_cleans_up_when_pulse_available() {
        let mut vmic = match VirtualMic::new() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("PulseAudio/PipeWire unavailable ({e:#}); skipping live VirtualMic test");
                return;
            }
        };
        let source_name = vmic.source_name().to_owned();
        assert!(source_name.starts_with("iroh_view_mic_"));
        assert_eq!(vmic.description(), "IrohView Microphone");

        // Feed one real mono Opus packet and exercise idle flush before dropping.
        let mut enc = AudioEncoder::new(opus::Channels::Mono, SilenceGate::new(false)).unwrap();
        let tone = [2000i16; 480];
        let frame = enc.encode_pcm(&tone, 2000).unwrap().unwrap();
        vmic.play(&frame).unwrap();
        vmic.on_idle();
        drop(vmic);
    }
}
