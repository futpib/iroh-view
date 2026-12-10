use anyhow::{Result, ensure};
use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const ALPN: &[u8] = b"iroh-view/1";
pub const VERSION: u32 = 1;
pub const MAX_MESSAGE: usize = 1024 * 1024;
pub const MAX_FRAME: usize = 8 * 1024 * 1024;
pub const MAX_SOURCES: usize = 16;
pub const HEADER: usize = 32;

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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Selection {
    Window(u64),
    App(String),
    Screen(String),
    Layout,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamRequest {
    #[serde(default)]
    pub profile: bool,
    pub selection: Selection,
    pub fps: u32,
    pub bitrate: u32,
    #[serde(default)]
    pub adaptive_bitrate: bool,
    #[serde(default)]
    pub qp: Option<u8>,
    pub encoder: String,
    pub audio: bool,
    pub input: bool,
}

impl StreamRequest {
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
        ensure!(
            ["auto", "h264_nvenc", "h264_vaapi", "libx264"].contains(&self.encoder.as_str()),
            "unsupported encoder"
        );
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BootstrapRequest {
    pub version: u32,
    pub client: iroh::EndpointId,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct BootstrapReply {
    pub version: u32,
    pub addr: iroh::EndpointAddr,
    pub session: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ClientMessage {
    List,
    Subscribe(StreamRequest),
    Keyframe(u64),
    Input(Input),
    Stop,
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
    ReleaseAll,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServerMessage {
    Performance(Vec<crate::metrics::HostTiming>),
    Sources(Vec<Source>),
    Encoder {
        source: u64,
        name: String,
        capture: String,
        #[serde(default)]
        qp: Option<u8>,
        #[serde(default)]
        adaptive_bitrate: bool,
    },
    Error(String),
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

#[derive(Debug, Clone)]
pub struct MediaFrame {
    pub source: u64,
    pub sequence: u64,
    pub key: bool,
    pub data: Vec<u8>,
}

pub fn fragments(frame: &MediaFrame, mtu: usize) -> Result<Vec<Bytes>> {
    ensure!(mtu > HEADER && mtu <= 65535, "invalid datagram MTU");
    ensure!(
        !frame.data.is_empty() && frame.data.len() <= MAX_FRAME,
        "invalid frame size"
    );
    let chunk = mtu - HEADER;
    let count = frame.data.len().div_ceil(chunk);
    ensure!(count <= u16::MAX as usize, "too many fragments");
    Ok(frame
        .data
        .chunks(chunk)
        .enumerate()
        .map(|(i, payload)| {
            let mut b = BytesMut::with_capacity(HEADER + payload.len());
            b.put_slice(b"IV01");
            b.put_u64(frame.source);
            b.put_u64(frame.sequence);
            b.put_u32(frame.data.len() as u32);
            b.put_u16(i as u16);
            b.put_u16(count as u16);
            b.put_u16(chunk as u16);
            b.put_u8(u8::from(frame.key));
            b.put_u8(0);
            b.put_slice(payload);
            b.freeze()
        })
        .collect())
}

struct Pending {
    sequence: u64,
    key: bool,
    data: Vec<u8>,
    seen: Vec<bool>,
    received: usize,
    chunk: usize,
    started: Instant,
}

#[derive(Default)]
pub struct Reassembler {
    pending: HashMap<u64, Pending>,
    completed: HashMap<u64, u64>,
}

impl Reassembler {
    pub fn retain_sources(&mut self, sources: &[u64]) {
        self.pending.retain(|id, _| sources.contains(id));
        self.completed.retain(|id, _| sources.contains(id));
    }
    pub fn push(&mut self, data: &[u8]) -> Result<Option<MediaFrame>> {
        ensure!(
            data.len() >= HEADER && &data[..4] == b"IV01",
            "invalid media header"
        );
        let source = u64::from_be_bytes(data[4..12].try_into()?);
        let sequence = u64::from_be_bytes(data[12..20].try_into()?);
        let size = u32::from_be_bytes(data[20..24].try_into()?) as usize;
        let index = u16::from_be_bytes(data[24..26].try_into()?) as usize;
        let count = u16::from_be_bytes(data[26..28].try_into()?) as usize;
        let chunk = u16::from_be_bytes(data[28..30].try_into()?) as usize;
        let key = data[30] != 0;
        ensure!(
            size > 0 && size <= MAX_FRAME && chunk > 0,
            "invalid frame bounds"
        );
        ensure!(
            count == size.div_ceil(chunk) && index < count,
            "invalid fragment count"
        );
        let offset = index * chunk;
        let length = chunk.min(size - offset);
        ensure!(data.len() == HEADER + length, "invalid fragment length");
        if self
            .completed
            .get(&source)
            .is_some_and(|last| sequence <= *last)
        {
            return Ok(None);
        }
        self.pending
            .retain(|_, p| p.started.elapsed() < Duration::from_millis(250));
        if let Some(p) = self.pending.get(&source) {
            if sequence < p.sequence {
                return Ok(None);
            }
            if sequence > p.sequence {
                self.pending.remove(&source);
            }
        }
        if !self.pending.contains_key(&source) {
            ensure!(
                self.pending.len() < MAX_SOURCES + 1,
                "too many media tracks"
            );
            let allocated: usize = self.pending.values().map(|p| p.data.len()).sum();
            ensure!(
                allocated + size <= 32 * 1024 * 1024,
                "reassembly budget exceeded"
            );
            self.pending.insert(
                source,
                Pending {
                    sequence,
                    key,
                    data: vec![0; size],
                    seen: vec![false; count],
                    received: 0,
                    chunk,
                    started: Instant::now(),
                },
            );
        }
        let p = self.pending.get_mut(&source).unwrap();
        ensure!(
            p.data.len() == size && p.seen.len() == count && p.chunk == chunk && p.key == key,
            "inconsistent frame header"
        );
        if !p.seen[index] {
            p.data[offset..offset + length].copy_from_slice(&data[HEADER..]);
            p.seen[index] = true;
            p.received += 1;
        }
        if p.received != count {
            return Ok(None);
        }
        let p = self.pending.remove(&source).unwrap();
        ensure!(
            self.completed.contains_key(&source) || self.completed.len() < MAX_SOURCES + 1,
            "too many media tracks"
        );
        self.completed.insert(source, sequence);
        Ok(Some(MediaFrame {
            source,
            sequence,
            key,
            data: p.data,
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
        request.validate().unwrap();
    }
    #[test]
    fn reordered_duplicates_and_stale_frames() {
        let frame = MediaFrame {
            source: 12,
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
            source: 1,
            sequence: 1,
            key: false,
            data: vec![8; 4000],
        };
        let new = MediaFrame {
            source: 1,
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
            source: 1,
            sequence: 1,
            key: true,
            data: vec![0; 100],
        };
        let mut p = fragments(&frame, 1200).unwrap()[0].to_vec();
        p[20..24].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(Reassembler::default().push(&p).is_err());
    }
}
