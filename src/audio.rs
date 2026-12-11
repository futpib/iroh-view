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
        })
    }
    pub fn frame(&mut self) -> Result<MediaFrame> {
        let mut bytes = [0u8; 1920];
        self.stream.read(&mut bytes)?;
        let pcm: Vec<i16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|x| i16::from_ne_bytes([x[0], x[1]]))
            .collect();
        let data = self.encoder.encode_vec(&pcm, 1200)?;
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
}
impl Playback {
    pub fn new() -> Result<Self> {
        Ok(Self {
            stream: stream(Direction::Playback)?,
            decoder: opus::Decoder::new(48000, opus::Channels::Stereo)?,
        })
    }
    pub fn play(&mut self, frame: &MediaFrame) -> Result<()> {
        let mut pcm = [0i16; 1920];
        let n = self.decoder.decode(&frame.data, &mut pcm, false)?;
        let bytes: Vec<u8> = pcm[..n * 2].iter().flat_map(|s| s.to_ne_bytes()).collect();
        self.stream.write(&bytes)?;
        Ok(())
    }
}
