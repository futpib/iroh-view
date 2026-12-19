use crate::protocol::MediaFrame;
use anyhow::Result;
use libpulse_binding::{
    def::BufferAttr,
    sample::{Format, Spec},
    stream::Direction,
};
use libpulse_simple_binding::Simple;
use std::time::Duration;

/// Peak PCM amplitude (out of 32768) at or below which a 10 ms frame is treated as silent.
/// 2 LSB (~-84 dBFS) ignores digital zeros and 16-bit mixer dither without clipping quiet audio.
pub const SILENCE_PEAK_THRESHOLD: u16 = 2;

/// Number of consecutive 10 ms silent frames (500 ms) to keep encoding and transmitting after
/// audio stops before suppressing transmission. Preserves brief pauses/fades, lets Opus encoder
/// and decoder states decay to zero, and flushes the viewer's playback buffer with clean silence.
pub const HANGOVER_FRAMES: u32 = 50;

/// How long the viewer playback thread waits after the last received audio packet before flushing
/// its PulseAudio buffer, resetting the Opus decoder, and sleeping without timer wakeups.
pub const PLAYBACK_IDLE_TIMEOUT: Duration = Duration::from_millis(250);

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

struct AudioEncoder {
    encoder: opus::Encoder,
    gate: SilenceGate,
    sequence: u64,
}

impl AudioEncoder {
    fn new(gate: SilenceGate) -> Result<Self> {
        Ok(Self {
            encoder: opus::Encoder::new(
                48000,
                opus::Channels::Stereo,
                opus::Application::LowDelay,
            )?,
            gate,
            sequence: 0,
        })
    }

    fn encode_pcm(&mut self, pcm: &[i16], peak: u16) -> Result<Option<MediaFrame>> {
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
            source: 0,
            sequence: self.sequence,
            key: true,
            data,
        }))
    }
}

pub struct Capture {
    stream: Simple,
    encoder: AudioEncoder,
    bytes: [u8; 1920],
    pcm: [i16; 960],
}

impl Capture {
    pub fn new() -> Result<Self> {
        Ok(Self {
            stream: stream(Direction::Record)?,
            encoder: AudioEncoder::new(SilenceGate::from_env())?,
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

pub struct Playback {
    stream: Simple,
    decoder: opus::Decoder,
    pcm: [i16; 1920],
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn peak_of(pcm: &[i16]) -> u16 {
        pcm.iter().fold(0u16, |acc, &s| acc.max(s.unsigned_abs()))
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
        assert_eq!(gate.observe(i16::MIN.unsigned_abs()), GateDecision::Emit { resumed: false });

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
        let mut enc = AudioEncoder::new(SilenceGate::with_params(true, 2, 4)).unwrap();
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
}
