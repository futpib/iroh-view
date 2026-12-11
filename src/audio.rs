use crate::protocol::MediaFrame;
use anyhow::Result;
use libpulse_binding::{
    def::BufferAttr,
    sample::{Format, Spec},
    stream::Direction,
};
use libpulse_simple_binding::Simple;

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

pub struct Capture {
    stream: Simple,
    encoder: opus::Encoder,
    sequence: u64,
    bytes: [u8; 1920],
    pcm: [i16; 960],
}
impl Capture {
    pub fn new() -> Result<Self> {
        Ok(Self {
            stream: stream(Direction::Record)?,
            encoder: opus::Encoder::new(
                48000,
                opus::Channels::Stereo,
                opus::Application::LowDelay,
            )?,
            sequence: 0,
            bytes: [0u8; 1920],
            pcm: [0i16; 960],
        })
    }
    pub fn frame(&mut self) -> Result<MediaFrame> {
        self.stream.read(&mut self.bytes)?;
        for (dst, chunk) in self.pcm.iter_mut().zip(self.bytes.chunks_exact(2)) {
            *dst = i16::from_ne_bytes([chunk[0], chunk[1]]);
        }
        let data = self.encoder.encode_vec(&self.pcm, 1200)?;
        self.sequence += 1;
        Ok(MediaFrame {
            source: 0,
            sequence: self.sequence,
            key: true,
            data,
        })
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
}
