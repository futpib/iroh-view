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
    #[serde(default)]
    pub primary: bool,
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
        ensure!(self.fec <= 50, "FEC must be 0..50 percent");
        ensure!(
            !(self.yuv444 && (self.bit10 || self.hdr)),
            "10-bit/HDR cannot be combined with YUV 4:4:4 yet"
        );
        ensure!(
            ["", "auto", "x11", "kms", "pipewire"].contains(&self.capture.as_str()),
            "unsupported capture backend"
        );
        ensure!(
            ["", "auto", "fast", "balanced", "high"].contains(&self.quality.as_str()),
            "unsupported quality preset"
        );
        ensure!(
            [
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
                "libx264",
            ]
            .contains(&self.encoder.as_str()),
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

/// Extract sorted, case-insensitively deduplicated open application names from window sources.
pub fn extract_open_apps(sources: &[Source]) -> Vec<String> {
    let mut apps: Vec<String> = Vec::new();
    for s in sources {
        if s.kind != "window" {
            continue;
        }
        let app = s.app.trim();
        if app.is_empty() || app.eq_ignore_ascii_case("IrohView") || app.eq_ignore_ascii_case("iroh-view") {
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

#[derive(Debug, Clone)]
pub struct MediaFrame {
    pub source: u64,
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
        slab.put_u64(frame.source);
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
    pending: HashMap<u64, Pending>,
    completed: HashMap<u64, u64>,
    unrecoverable_loss: Option<u64>,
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

    pub fn retain_sources(&mut self, sources: &[u64]) {
        self.pending.retain(|id, _| sources.contains(id));
        self.completed.retain(|id, _| sources.contains(id));
    }

    /// Returns a video source ID if the last `push()` detected unrecoverable packet loss early
    /// (either an abandoned incomplete prior frame or mid-frame loss exceeding FEC capacity).
    pub fn take_loss_signal(&mut self) -> Option<u64> {
        self.unrecoverable_loss.take()
    }
    pub fn push(&mut self, data: &[u8]) -> Result<Option<MediaFrame>> {
        ensure!(
            data.len() >= HEADER && (&data[..4] == b"IV01" || &data[..4] == b"IV02"),
            "invalid media header"
        );
        let source = u64::from_be_bytes(data[4..12].try_into()?);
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
            .get(&source)
            .is_some_and(|last| sequence <= *last)
        {
            return Ok(None);
        }
        let new_frame = match self.pending.get(&source) {
            Some(p) if sequence < p.sequence => return Ok(None),
            Some(p) if sequence > p.sequence => {
                if source != 0 && !p.loss_signaled && !key {
                    self.unrecoverable_loss = Some(source);
                    self.early_loss_signals += 1;
                }
                if let Some(abandoned) = self.pending.remove(&source) {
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
                source,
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
        let p = self.pending.get_mut(&source).unwrap();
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
            if source != 0 && !p.loss_signaled && p.in_order_steps >= 4 {
                let missing_below_max = (p.max_index + 1).saturating_sub(p.received);
                if missing_below_max > recovery_count + REORDER_SLACK {
                    p.loss_signaled = true;
                    self.unrecoverable_loss = Some(source);
                    self.early_loss_signals += 1;
                }
            }
            return Ok(None);
        }
        let mut p = self.pending.remove(&source).unwrap();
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
            self.completed.contains_key(&source) || self.completed.len() < MAX_SOURCES + 1,
            "too many media tracks"
        );
        self.completed.insert(source, sequence);
        Ok(Some(MediaFrame {
            source,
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

    #[test]
    fn fec_recovers_missing_data_and_parity_with_reordering_and_duplicates() {
        for size in [1, 99, 1201, 100_123] {
            let frame = MediaFrame {
                source: 7,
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
            source: 7,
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
                bitrate: 50_000,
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
            };
            req.validate().unwrap();
        }
        // Simulate a 250 KB 4K keyframe with 20% FEC and 10% packet loss.
        let frame = MediaFrame {
            source: 1,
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
            source: 1,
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
        let frame = MediaFrame {
            source: 42,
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
        assert_eq!(r.take_loss_signal(), Some(42));
        // Only signals once per unrecoverable frame.
        assert!(r.push(&packets[21]).unwrap().is_none());
        assert_eq!(r.take_loss_signal(), None);

        // Case B: Abandoned incomplete frame followed by a newer non-keyframe immediately signals loss.
        let f2 = MediaFrame {
            source: 42,
            sequence: 2,
            key: false,
            data: vec![8; 6_000],
        };
        let f3 = MediaFrame {
            source: 42,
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
        assert_eq!(r2.take_loss_signal(), Some(42));
    }

    #[test]
    fn stream_request_validates_auto_and_explicit_quality_modes() {
        let base = StreamRequest {
            selection: Selection::Layout,
            fps: 60,
            bitrate: 25_000,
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
}
