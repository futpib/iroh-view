//! Opt-in viewer webcam -> host virtual webcam pipeline.
//!
//! Privacy & lifecycle invariants (matching viewer microphone rules):
//! - Always OFF by default and never persisted in `config.toml`.
//! - Hard wire-level [`WebcamSendGate`] prevents outbound `SetWebcam { enabled: true }` or
//!   webcam datagrams unless explicitly opted in for the current session.
//! - Capture devices (V4L2 or PipeWire) and host virtual cameras (PipeWire `Video/Source` or
//!   `v4l2loopback`) are opened lazily on demand and torn down deterministically via RAII on
//!   stop, error, or disconnect.

use crate::protocol::{MediaChannel, MediaFrame};
use anyhow::{Context as _, Result, bail, ensure};
use ffmpeg_next as ff;
use ff::{
    codec,
    format::Pixel,
    frame,
    software::scaling::{context::Context as Scaler, flag::Flags},
};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub const DEFAULT_WEBCAM_WIDTH: u32 = 1280;
pub const DEFAULT_WEBCAM_HEIGHT: u32 = 720;
pub const DEFAULT_WEBCAM_FPS: u32 = 30;
pub const MIN_WEBCAM_DIM: u32 = 160;
pub const MAX_WEBCAM_DIM: u32 = 1920;
pub const MIN_WEBCAM_FPS: u32 = 5;
pub const MAX_WEBCAM_FPS: u32 = 60;
pub const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_millis(500);

/// Hard wire-level gate ensuring viewer webcam datagrams and activation requests can never be
/// transmitted to the host unless opt-in webcam forwarding is currently enabled for this session.
#[derive(Debug, Default)]
pub struct WebcamSendGate {
    enabled: AtomicBool,
}

impl WebcamSendGate {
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

/// Pure, clock-injected decoder recovery state machine for host-side webcam reception.
/// Ensures broken delta frames after packet loss or startup never corrupt the virtual camera,
/// while rate-limiting `WebcamKeyframe` requests to the viewer.
#[derive(Debug, Clone)]
pub struct WebcamRecoveryGate {
    waiting_for_keyframe: bool,
    last_sequence: Option<u64>,
    last_request_at: Option<Instant>,
    cooldown: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryDecision {
    pub decode: bool,
    pub request_keyframe: bool,
}

impl Default for WebcamRecoveryGate {
    fn default() -> Self {
        Self::new(KEYFRAME_REQUEST_COOLDOWN)
    }
}

impl WebcamRecoveryGate {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            waiting_for_keyframe: true,
            last_sequence: None,
            last_request_at: None,
            cooldown,
        }
    }

    fn maybe_request(&mut self, now: Instant) -> bool {
        let can_request = self
            .last_request_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= self.cooldown);
        if can_request {
            self.last_request_at = Some(now);
            true
        } else {
            false
        }
    }

    /// Record an unrecoverable datagram loss reported by the reassembler.
    pub fn on_packet_loss(&mut self, now: Instant) -> bool {
        self.waiting_for_keyframe = true;
        self.maybe_request(now)
    }

    /// Evaluate an incoming reassembled webcam frame.
    pub fn observe_frame(&mut self, sequence: u64, key: bool, now: Instant) -> RecoveryDecision {
        // Ignore stale/duplicate frames that predate what we already processed.
        if let Some(last) = self.last_sequence
            && sequence <= last
        {
            return RecoveryDecision {
                decode: false,
                request_keyframe: false,
            };
        }
        if key {
            self.waiting_for_keyframe = false;
            self.last_sequence = Some(sequence);
            return RecoveryDecision {
                decode: true,
                request_keyframe: false,
            };
        }
        let gap = self.last_sequence.is_some_and(|last| sequence != last + 1);
        if self.waiting_for_keyframe || gap {
            self.waiting_for_keyframe = true;
            let request_keyframe = self.maybe_request(now);
            return RecoveryDecision {
                decode: false,
                request_keyframe,
            };
        }
        self.last_sequence = Some(sequence);
        RecoveryDecision {
            decode: true,
            request_keyframe: false,
        }
    }

    /// Force waiting for a fresh keyframe after a decoder error.
    pub fn on_decode_error(&mut self, now: Instant) -> bool {
        self.waiting_for_keyframe = true;
        self.maybe_request(now)
    }

    #[cfg(test)]
    pub fn is_waiting_for_keyframe(&self) -> bool {
        self.waiting_for_keyframe
    }
}

/// Clamp requested webcam dimensions & FPS to even, safe bounds for H.264 and virtual cameras.
pub fn normalize_webcam_params(width: u32, height: u32, fps: u32) -> (u32, u32, u32) {
    let w = if width == 0 {
        DEFAULT_WEBCAM_WIDTH
    } else {
        width.clamp(MIN_WEBCAM_DIM, MAX_WEBCAM_DIM) & !1
    };
    let h = if height == 0 {
        DEFAULT_WEBCAM_HEIGHT
    } else {
        height.clamp(MIN_WEBCAM_DIM, MAX_WEBCAM_DIM) & !1
    };
    let f = if fps == 0 {
        DEFAULT_WEBCAM_FPS
    } else {
        fps.clamp(MIN_WEBCAM_FPS, MAX_WEBCAM_FPS)
    };
    (w, h, f)
}

pub fn parse_webcam_size_str(raw: &str) -> Option<(u32, u32)> {
    let (w, h) = raw.trim().split_once(['x', 'X'])?;
    let w: u32 = w.trim().parse().ok()?;
    let h: u32 = h.trim().parse().ok()?;
    if w >= MIN_WEBCAM_DIM && h >= MIN_WEBCAM_DIM {
        let (nw, nh, _) = normalize_webcam_params(w, h, DEFAULT_WEBCAM_FPS);
        Some((nw, nh))
    } else {
        None
    }
}

pub fn desired_webcam_params_from_env() -> (u32, u32, u32) {
    let (w, h) = std::env::var("IROH_VIEW_WEBCAM_SIZE")
        .ok()
        .and_then(|v| parse_webcam_size_str(&v))
        .unwrap_or((DEFAULT_WEBCAM_WIDTH, DEFAULT_WEBCAM_HEIGHT));
    let fps = std::env::var("IROH_VIEW_WEBCAM_FPS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_WEBCAM_FPS);
    normalize_webcam_params(w, h, fps)
}

/// Reasonable H.264 bitrate ceiling for webcam video based on pixel count & FPS (1.0..4.0 Mbps).
pub fn default_webcam_bitrate_bps(width: u32, height: u32, fps: u32) -> usize {
    if let Some(kbps) = std::env::var("IROH_VIEW_WEBCAM_BITRATE")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&k| (200..=20_000).contains(&k))
    {
        return kbps * 1000;
    }
    let pixels_per_sec = u64::from(width) * u64::from(height) * u64::from(fps);
    let ref_720p30 = 1280u64 * 720 * 30;
    let scaled = (2_500_000u64 * pixels_per_sec) / ref_720p30.max(1);
    scaled.clamp(1_000_000, 4_000_000) as usize
}

/// Pixel format of raw frames produced by a capture source or consumed by a virtual camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawPixelFormat {
    I420,
    Nv12,
    Yuyv,
    Rgb24,
    Bgr24,
    Rgba,
    Bgra,
    Rgbx,
    Bgrx,
}

impl RawPixelFormat {
    pub fn ff_pixel(self) -> Pixel {
        match self {
            Self::I420 => Pixel::YUV420P,
            Self::Nv12 => Pixel::NV12,
            Self::Yuyv => Pixel::YUYV422,
            Self::Rgb24 => Pixel::RGB24,
            Self::Bgr24 => Pixel::BGR24,
            Self::Rgba | Self::Rgbx => Pixel::RGBA,
            Self::Bgra | Self::Bgrx => Pixel::BGRA,
        }
    }

    pub fn tight_stride(self, width: u32) -> u32 {
        match self {
            Self::I420 | Self::Nv12 => width,
            Self::Yuyv => width * 2,
            Self::Rgb24 | Self::Bgr24 => width * 3,
            Self::Rgba | Self::Bgra | Self::Rgbx | Self::Bgrx => width * 4,
        }
    }

    pub fn frame_bytes(self, width: u32, height: u32) -> usize {
        let w = width as usize;
        let h = height as usize;
        match self {
            Self::I420 | Self::Nv12 => w * h * 3 / 2,
            Self::Yuyv => w * h * 2,
            Self::Rgb24 | Self::Bgr24 => w * h * 3,
            Self::Rgba | Self::Bgra | Self::Rgbx | Self::Bgrx => w * h * 4,
        }
    }
}

/// Raw frame acquired from a local webcam before H.264 encoding.
pub enum RawWebcamFrame {
    Pixels {
        format: RawPixelFormat,
        width: u32,
        height: u32,
        stride: usize,
        data: Vec<u8>,
    },
    Mjpeg(Vec<u8>),
}

/// Low-latency software H.264 encoder for viewer webcam video (`YUV420P` -> Annex-B H.264).
pub struct WebcamEncoder {
    encoder: ff::encoder::Video,
    width: u32,
    height: u32,
    fps: u32,
    scaler: Option<(Pixel, u32, u32, Scaler)>,
    mjpeg_decoder: Option<ff::decoder::Video>,
    yuv_frame: frame::Video,
    pts: i64,
    sequence: u64,
}

// SAFETY: WebcamEncoder is owned exclusively by one capture thread at a time.
unsafe impl Send for WebcamEncoder {}

impl WebcamEncoder {
    pub fn new(width: u32, height: u32, fps: u32) -> Result<Self> {
        let (width, height, fps) = normalize_webcam_params(width, height, fps);
        let bitrate = default_webcam_bitrate_bps(width, height, fps);

        let (codec, is_x264) = if let Some(c) = ff::encoder::find_by_name("libx264") {
            (c, true)
        } else if let Some(c) = ff::encoder::find_by_name("libopenh264") {
            (c, false)
        } else {
            (
                ff::encoder::find(codec::Id::H264)
                    .context("no H.264 software encoder (libx264/libopenh264) available for webcam")?,
                false,
            )
        };

        let ctx = codec::context::Context::new_with_codec(codec);
        let mut enc = ctx.encoder().video()?;
        enc.set_width(width);
        enc.set_height(height);
        enc.set_format(Pixel::YUV420P);
        enc.set_time_base(ff::Rational(1, fps as i32));
        enc.set_frame_rate(Some(ff::Rational(fps as i32, 1)));
        enc.set_bit_rate(bitrate);
        enc.set_max_bit_rate(bitrate);
        unsafe {
            (*enc.as_mut_ptr()).rc_buffer_size = (bitrate / 2).max(200_000) as i32;
        }
        enc.set_gop(fps * 2);
        enc.set_max_b_frames(0);
        enc.set_threading(codec::threading::Config {
            kind: codec::threading::Type::Slice,
            count: 2,
        });
        let mut opts = ff::Dictionary::new();
        if is_x264 {
            opts.set("preset", "ultrafast");
            opts.set("tune", "zerolatency");
            opts.set("profile", "baseline");
            opts.set("x264-params", "repeat-headers=1:annexb=1:scenecut=0:rc-lookahead=0");
        }
        let encoder = enc
            .open_with(opts)
            .context("failed to open H.264 webcam encoder")?;

        let yuv_frame = frame::Video::new(Pixel::YUV420P, width, height);
        Ok(Self {
            encoder,
            width,
            height,
            fps,
            scaler: None,
            mjpeg_decoder: None,
            yuv_frame,
            pts: 0,
            sequence: 0,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    fn convert_to_yuv(&mut self, src: &frame::Video) -> Result<()> {
        let src_fmt = src.format();
        let src_w = src.width();
        let src_h = src.height();
        ensure!(src_w > 0 && src_h > 0, "empty source webcam frame");
        if src_fmt == Pixel::YUV420P && src_w == self.width && src_h == self.height {
            copy_yuv420p_frame(src, &mut self.yuv_frame);
            return Ok(());
        }
        let need_rebuild = !matches!(
            self.scaler,
            Some((f, w, h, _)) if f == src_fmt && w == src_w && h == src_h
        );
        if need_rebuild {
            let scaler = Scaler::get(
                src_fmt,
                src_w,
                src_h,
                Pixel::YUV420P,
                self.width,
                self.height,
                Flags::FAST_BILINEAR,
            )
            .context("failed to create webcam pixel format converter")?;
            self.scaler = Some((src_fmt, src_w, src_h, scaler));
        }
        let (_, _, _, scaler) = self.scaler.as_mut().unwrap();
        scaler
            .run(src, &mut self.yuv_frame)
            .context("webcam swscale conversion failed")?;
        Ok(())
    }

    pub fn encode_raw(
        &mut self,
        raw: &RawWebcamFrame,
        force_keyframe: bool,
    ) -> Result<Option<MediaFrame>> {
        match raw {
            RawWebcamFrame::Mjpeg(jpeg) => {
                if self.mjpeg_decoder.is_none() {
                    let dec_codec = ff::decoder::find(codec::Id::MJPEG)
                        .context("FFmpeg MJPEG decoder not available")?;
                    let dec = codec::context::Context::new_with_codec(dec_codec)
                        .decoder()
                        .video()
                        .context("failed to open MJPEG decoder")?;
                    self.mjpeg_decoder = Some(dec);
                }
                let dec = self.mjpeg_decoder.as_mut().unwrap();
                let pkt = ff::Packet::copy(jpeg);
                dec.send_packet(&pkt)
                    .context("MJPEG decoder send_packet failed")?;
                let mut decoded = frame::Video::empty();
                if dec.receive_frame(&mut decoded).is_err() {
                    return Ok(None);
                }
                self.convert_to_yuv(&decoded)?;
            }
            RawWebcamFrame::Pixels {
                format,
                width,
                height,
                stride,
                data,
            } => {
                let mut src = frame::Video::new(format.ff_pixel(), *width, *height);
                pack_raw_into_avframe(*format, *width, *height, *stride, data, &mut src)?;
                self.convert_to_yuv(&src)?;
            }
        }

        self.yuv_frame.set_pts(Some(self.pts));
        self.pts += 1;
        unsafe {
            let ptr = self.yuv_frame.as_mut_ptr();
            (*ptr).pict_type = if force_keyframe || self.sequence == 0 {
                ff::ffi::AVPictureType::AV_PICTURE_TYPE_I
            } else {
                ff::ffi::AVPictureType::AV_PICTURE_TYPE_NONE
            };
        }
        self.encoder
            .send_frame(&self.yuv_frame)
            .context("webcam H.264 encode send_frame failed")?;
        let mut pkt = ff::Packet::empty();
        match self.encoder.receive_packet(&mut pkt) {
            Ok(()) => {
                let Some(bytes) = pkt.data() else {
                    return Ok(None);
                };
                if bytes.is_empty() {
                    return Ok(None);
                }
                self.sequence += 1;
                Ok(Some(MediaFrame {
                    channel: MediaChannel::webcam(),
                    sequence: self.sequence,
                    key: pkt.is_key(),
                    data: bytes.to_vec(),
                }))
            }
            Err(ff::Error::Other { errno }) if errno == ff::ffi::EAGAIN as i32 => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

/// Low-latency software H.264 decoder for host-side virtual webcam playback.
pub struct WebcamDecoder {
    decoder: ff::decoder::Video,
    scaler: Option<(Pixel, u32, u32, Pixel, u32, u32, Scaler)>,
    decoded: frame::Video,
    converted: frame::Video,
}

// SAFETY: WebcamDecoder is owned exclusively by one playback thread at a time.
unsafe impl Send for WebcamDecoder {}

impl WebcamDecoder {
    pub fn new() -> Result<Self> {
        let dec_codec =
            ff::decoder::find(codec::Id::H264).context("FFmpeg H.264 decoder unavailable")?;
        let mut ctx = codec::context::Context::new_with_codec(dec_codec);
        unsafe {
            (*ctx.as_mut_ptr()).flags |= ff::ffi::AV_CODEC_FLAG_LOW_DELAY as i32;
            (*ctx.as_mut_ptr()).flags2 |= ff::ffi::AV_CODEC_FLAG2_FAST as i32;
        }
        let decoder = ctx
            .decoder()
            .video()
            .context("failed to open H.264 webcam decoder")?;
        Ok(Self {
            decoder,
            scaler: None,
            decoded: frame::Video::empty(),
            converted: frame::Video::empty(),
        })
    }

    /// Decode an incoming H.264 `MediaFrame` and pack the resulting pixels into `out` in
    /// `(dst_format, dst_width, dst_height)` with tightly packed row strides.
    pub fn decode_into(
        &mut self,
        frame_data: &[u8],
        dst_format: RawPixelFormat,
        dst_width: u32,
        dst_height: u32,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let pkt = ff::Packet::copy(frame_data);
        self.decoder
            .send_packet(&pkt)
            .context("webcam H.264 decode send_packet failed")?;
        match self.decoder.receive_frame(&mut self.decoded) {
            Ok(()) => (),
            Err(ff::Error::Other { errno }) if errno == ff::ffi::EAGAIN as i32 => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        let src_fmt = self.decoded.format();
        let src_w = self.decoded.width();
        let src_h = self.decoded.height();
        let dst_pix = dst_format.ff_pixel();
        if src_fmt == dst_pix && src_w == dst_width && src_h == dst_height {
            unpack_avframe_packed(&self.decoded, dst_format, dst_width, dst_height, out);
            return Ok(true);
        }
        let need_rebuild = !matches!(
            self.scaler,
            Some((sf, sw, sh, df, dw, dh, _))
                if sf == src_fmt
                    && sw == src_w
                    && sh == src_h
                    && df == dst_pix
                    && dw == dst_width
                    && dh == dst_height
        );
        if need_rebuild {
            let scaler = Scaler::get(
                src_fmt,
                src_w,
                src_h,
                dst_pix,
                dst_width,
                dst_height,
                Flags::FAST_BILINEAR,
            )
            .context("failed to create host webcam output scaler")?;
            self.converted = frame::Video::new(dst_pix, dst_width, dst_height);
            self.scaler = Some((src_fmt, src_w, src_h, dst_pix, dst_width, dst_height, scaler));
        }
        let (_, _, _, _, _, _, scaler) = self.scaler.as_mut().unwrap();
        scaler
            .run(&self.decoded, &mut self.converted)
            .context("host webcam swscale failed")?;
        unpack_avframe_packed(&self.converted, dst_format, dst_width, dst_height, out);
        Ok(true)
    }
}

fn copy_yuv420p_frame(src: &frame::Video, dst: &mut frame::Video) {
    let w = dst.width() as usize;
    let h = dst.height() as usize;
    for (plane, (pw, ph)) in [(w, h), (w / 2, h / 2), (w / 2, h / 2)]
        .into_iter()
        .enumerate()
    {
        let s_stride = src.stride(plane);
        let d_stride = dst.stride(plane);
        let s_data = src.data(plane);
        let d_data = dst.data_mut(plane);
        for row in 0..ph {
            d_data[row * d_stride..row * d_stride + pw]
                .copy_from_slice(&s_data[row * s_stride..row * s_stride + pw]);
        }
    }
}

fn pack_raw_into_avframe(
    format: RawPixelFormat,
    width: u32,
    height: u32,
    stride: usize,
    data: &[u8],
    dst: &mut frame::Video,
) -> Result<()> {
    let w = width as usize;
    let h = height as usize;
    match format {
        RawPixelFormat::I420 => {
            let y_stride = if stride >= w { stride } else { w };
            let uv_stride = y_stride / 2;
            let y_size = y_stride * h;
            let u_size = uv_stride * (h / 2);
            ensure!(
                data.len() >= y_size + u_size * 2,
                "I420 buffer too small ({} < {})",
                data.len(),
                y_size + u_size * 2
            );
            copy_plane(dst, 0, &data[..y_size], y_stride, w, h);
            copy_plane(dst, 1, &data[y_size..y_size + u_size], uv_stride, w / 2, h / 2);
            copy_plane(
                dst,
                2,
                &data[y_size + u_size..y_size + u_size * 2],
                uv_stride,
                w / 2,
                h / 2,
            );
        }
        RawPixelFormat::Nv12 => {
            let y_stride = if stride >= w { stride } else { w };
            let y_size = y_stride * h;
            let uv_size = y_stride * (h / 2);
            ensure!(
                data.len() >= y_size + uv_size,
                "NV12 buffer too small ({} < {})",
                data.len(),
                y_size + uv_size
            );
            copy_plane(dst, 0, &data[..y_size], y_stride, w, h);
            copy_plane(dst, 1, &data[y_size..y_size + uv_size], y_stride, w, h / 2);
        }
        RawPixelFormat::Yuyv
        | RawPixelFormat::Rgb24
        | RawPixelFormat::Bgr24
        | RawPixelFormat::Rgba
        | RawPixelFormat::Bgra
        | RawPixelFormat::Rgbx
        | RawPixelFormat::Bgrx => {
            let row_bytes = format.tight_stride(width) as usize;
            let src_stride = if stride >= row_bytes { stride } else { row_bytes };
            ensure!(
                data.len() >= src_stride * h,
                "packed frame buffer too small ({} < {})",
                data.len(),
                src_stride * h
            );
            copy_plane(dst, 0, data, src_stride, row_bytes, h);
        }
    }
    Ok(())
}

fn copy_plane(
    dst: &mut frame::Video,
    plane: usize,
    src: &[u8],
    src_stride: usize,
    row_bytes: usize,
    rows: usize,
) {
    let dst_stride = dst.stride(plane);
    let dst_data = dst.data_mut(plane);
    for r in 0..rows {
        let s0 = r * src_stride;
        let d0 = r * dst_stride;
        dst_data[d0..d0 + row_bytes].copy_from_slice(&src[s0..s0 + row_bytes]);
    }
}

fn unpack_avframe_packed(
    src: &frame::Video,
    format: RawPixelFormat,
    width: u32,
    height: u32,
    out: &mut Vec<u8>,
) {
    let w = width as usize;
    let h = height as usize;
    let total = format.frame_bytes(width, height);
    out.clear();
    out.reserve(total);
    match format {
        RawPixelFormat::I420 => {
            for (plane, (row_bytes, rows)) in [(w, h), (w / 2, h / 2), (w / 2, h / 2)]
                .into_iter()
                .enumerate()
            {
                let stride = src.stride(plane);
                let data = src.data(plane);
                for r in 0..rows {
                    out.extend_from_slice(&data[r * stride..r * stride + row_bytes]);
                }
            }
        }
        RawPixelFormat::Nv12 => {
            for (plane, (row_bytes, rows)) in [(w, h), (w, h / 2)].into_iter().enumerate() {
                let stride = src.stride(plane);
                let data = src.data(plane);
                for r in 0..rows {
                    out.extend_from_slice(&data[r * stride..r * stride + row_bytes]);
                }
            }
        }
        RawPixelFormat::Yuyv
        | RawPixelFormat::Rgb24
        | RawPixelFormat::Bgr24
        | RawPixelFormat::Rgba
        | RawPixelFormat::Bgra
        | RawPixelFormat::Rgbx
        | RawPixelFormat::Bgrx => {
            let row_bytes = format.tight_stride(width) as usize;
            let stride = src.stride(0);
            let data = src.data(0);
            for r in 0..h {
                out.extend_from_slice(&data[r * stride..r * stride + row_bytes]);
            }
        }
    }
}

/// Fill `out` with a valid black frame in `format` (used by virtual camera before first decoded
/// frame arrives).
pub fn fill_black_frame(format: RawPixelFormat, width: u32, height: u32, out: &mut Vec<u8>) {
    let total = format.frame_bytes(width, height);
    let w = width as usize;
    let h = height as usize;
    out.clear();
    out.resize(total, 0);
    match format {
        RawPixelFormat::I420 | RawPixelFormat::Nv12 => {
            // Y = 16 (video black), U/V = 128 (neutral chroma)
            out[..w * h].fill(16);
            out[w * h..].fill(128);
        }
        RawPixelFormat::Yuyv => {
            for px in out.chunks_exact_mut(4) {
                px[0] = 16;
                px[1] = 128;
                px[2] = 16;
                px[3] = 128;
            }
        }
        RawPixelFormat::Rgba | RawPixelFormat::Bgra | RawPixelFormat::Rgbx | RawPixelFormat::Bgrx => {
            for px in out.chunks_exact_mut(4) {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
                px[3] = 255;
            }
        }
        RawPixelFormat::Rgb24 | RawPixelFormat::Bgr24 => {}
    }
}

// ============================================================================
// Unix backend: V4L2 + PipeWire capture & PipeWire / v4l2loopback virtual cam
// ============================================================================

#[cfg(unix)]
mod unix_impl {
    use super::*;
    use std::{
        ffi::{CStr, CString, c_char, c_int, c_void},
        fs,
        os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        path::Path,
        ptr,
        sync::{
            Condvar, Mutex, OnceLock,
            atomic::{AtomicI32, AtomicU64, Ordering},
        },
    };

    static VIRTUAL_WEBCAM_COUNTER: AtomicU64 = AtomicU64::new(1);

    // ---- Linux V4L2 ABI constants & structs (verified against linux/videodev2.h) ----

    const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
    const V4L2_BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
    const V4L2_MEMORY_MMAP: u32 = 1;
    const V4L2_FIELD_NONE: u32 = 1;

    const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
    const V4L2_CAP_VIDEO_OUTPUT: u32 = 0x0000_0002;
    const V4L2_CAP_STREAMING: u32 = 0x0400_0000;
    const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;

    const V4L2_PIX_FMT_YUYV: u32 = u32::from_le_bytes(*b"YUYV");
    const V4L2_PIX_FMT_MJPEG: u32 = u32::from_le_bytes(*b"MJPG");
    const V4L2_PIX_FMT_NV12: u32 = u32::from_le_bytes(*b"NV12");
    const V4L2_PIX_FMT_YUV420: u32 = u32::from_le_bytes(*b"YU12");
    const V4L2_PIX_FMT_RGB24: u32 = u32::from_le_bytes(*b"RGB3");
    const V4L2_PIX_FMT_BGR24: u32 = u32::from_le_bytes(*b"BGR3");
    const V4L2_PIX_FMT_XBGR32: u32 = u32::from_le_bytes(*b"XR24");

    // Standard Linux ioctl encoding for `V` ('V' = 0x56).
    const VIDIOC_QUERYCAP: libc::Ioctl = 0x8068_5600u32 as libc::Ioctl;
    const VIDIOC_ENUM_FMT: libc::Ioctl = 0xc040_5602u32 as libc::Ioctl;
    const VIDIOC_S_FMT: libc::Ioctl = 0xc0d0_5605u32 as libc::Ioctl;
    const VIDIOC_REQBUFS: libc::Ioctl = 0xc014_5608u32 as libc::Ioctl;
    const VIDIOC_QUERYBUF: libc::Ioctl = 0xc058_5609u32 as libc::Ioctl;
    const VIDIOC_QBUF: libc::Ioctl = 0xc058_560fu32 as libc::Ioctl;
    const VIDIOC_DQBUF: libc::Ioctl = 0xc058_5611u32 as libc::Ioctl;
    const VIDIOC_STREAMON: libc::Ioctl = 0x4004_5612u32 as libc::Ioctl;
    const VIDIOC_STREAMOFF: libc::Ioctl = 0x4004_5613u32 as libc::Ioctl;
    const VIDIOC_S_PARM: libc::Ioctl = 0xc0cc_5616u32 as libc::Ioctl;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct V4l2Capability {
        driver: [u8; 16],
        card: [u8; 32],
        bus_info: [u8; 32],
        version: u32,
        capabilities: u32,
        device_caps: u32,
        reserved: [u32; 3],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct V4l2FmtDesc {
        index: u32,
        type_: u32,
        flags: u32,
        description: [u8; 32],
        pixelformat: u32,
        mbus_code: u32,
        reserved: [u32; 3],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct V4l2PixFormat {
        width: u32,
        height: u32,
        pixelformat: u32,
        field: u32,
        bytesperline: u32,
        sizeimage: u32,
        colorspace: u32,
        priv_: u32,
        flags: u32,
        enc: u32,
        quantization: u32,
        xfer_func: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct V4l2Format {
        type_: u32,
        _pad: u32,
        pix: V4l2PixFormat,
        _raw_tail: [u8; 200 - std::mem::size_of::<V4l2PixFormat>()],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct V4l2RequestBuffers {
        count: u32,
        type_: u32,
        memory: u32,
        capabilities: u32,
        flags: u8,
        reserved: [u8; 3],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct V4l2Timecode {
        type_: u32,
        flags: u32,
        frames: u8,
        seconds: u8,
        minutes: u8,
        hours: u8,
        userbits: [u8; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct V4l2Buffer {
        index: u32,
        type_: u32,
        bytesused: u32,
        flags: u32,
        field: u32,
        _pad0: u32,
        timestamp: libc::timeval,
        timecode: V4l2Timecode,
        sequence: u32,
        memory: u32,
        offset: u32,
        _pad_m: u32,
        length: u32,
        reserved2: u32,
        request_fd: i32,
        _pad1: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct V4l2Fract {
        numerator: u32,
        denominator: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct V4l2CaptureParm {
        capability: u32,
        capturemode: u32,
        timeperframe: V4l2Fract,
        extendedmode: u32,
        readbuffers: u32,
        reserved: [u32; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct V4l2StreamParm {
        type_: u32,
        capture: V4l2CaptureParm,
        _raw_tail: [u8; 200 - std::mem::size_of::<V4l2CaptureParm>()],
    }

    fn c_bytes_to_string(buf: &[u8]) -> String {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..len]).trim().to_owned()
    }

    fn xioctl(fd: RawFd, req: libc::Ioctl, arg: *mut c_void) -> std::io::Result<()> {
        loop {
            let rc = unsafe { libc::ioctl(fd, req, arg) };
            if rc == 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    fn v4l2_query_cap(fd: RawFd) -> std::io::Result<(String, String, u32)> {
        let mut cap: V4l2Capability = unsafe { std::mem::zeroed() };
        xioctl(fd, VIDIOC_QUERYCAP, (&mut cap as *mut V4l2Capability).cast())?;
        let eff_caps = if (cap.capabilities & V4L2_CAP_DEVICE_CAPS) != 0 {
            cap.device_caps
        } else {
            cap.capabilities
        };
        Ok((
            c_bytes_to_string(&cap.driver),
            c_bytes_to_string(&cap.card),
            eff_caps,
        ))
    }

    fn open_v4l2_fd(path: &Path, nonblock: bool) -> Result<OwnedFd> {
        let c_path = CString::new(path.to_string_lossy().as_bytes())
            .with_context(|| format!("invalid device path {}", path.display()))?;
        let mut flags = libc::O_RDWR | libc::O_CLOEXEC;
        if nonblock {
            flags |= libc::O_NONBLOCK;
        }
        let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
        ensure!(
            fd >= 0,
            "cannot open {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn list_v4l2_device_paths() -> Vec<std::path::PathBuf> {
        let mut entries: Vec<(u32, std::path::PathBuf)> = Vec::new();
        if let Ok(rd) = fs::read_dir("/dev") {
            for ent in rd.flatten() {
                let name = ent.file_name();
                let s = name.to_string_lossy();
                if let Some(rest) = s.strip_prefix("video")
                    && let Ok(num) = rest.parse::<u32>()
                {
                    entries.push((num, ent.path()));
                }
            }
        }
        entries.sort_by_key(|(n, _)| *n);
        entries.into_iter().map(|(_, p)| p).collect()
    }

    fn fourcc_to_raw_format(fourcc: u32) -> Option<RawPixelFormat> {
        match fourcc {
            V4L2_PIX_FMT_YUV420 => Some(RawPixelFormat::I420),
            V4L2_PIX_FMT_NV12 => Some(RawPixelFormat::Nv12),
            V4L2_PIX_FMT_YUYV => Some(RawPixelFormat::Yuyv),
            V4L2_PIX_FMT_RGB24 => Some(RawPixelFormat::Rgb24),
            V4L2_PIX_FMT_BGR24 => Some(RawPixelFormat::Bgr24),
            V4L2_PIX_FMT_XBGR32 => Some(RawPixelFormat::Bgrx),
            _ => None,
        }
    }

    struct MmapRegion {
        ptr: *mut c_void,
        len: usize,
    }

    unsafe impl Send for MmapRegion {}

    impl Drop for MmapRegion {
        fn drop(&mut self) {
            if !self.ptr.is_null() && self.len > 0 {
                unsafe {
                    libc::munmap(self.ptr, self.len);
                }
            }
        }
    }

    struct V4l2Capture {
        fd: OwnedFd,
        buffers: Vec<MmapRegion>,
        streaming: bool,
        width: u32,
        height: u32,
        fps: u32,
        stride: usize,
        pixel_format: u32,
        description: String,
    }

    impl V4l2Capture {
        fn open(path: &Path, req_w: u32, req_h: u32, req_fps: u32) -> Result<Self> {
            let fd = open_v4l2_fd(path, true)?;
            let (driver, card, caps) = v4l2_query_cap(fd.as_raw_fd())
                .with_context(|| format!("VIDIOC_QUERYCAP failed for {}", path.display()))?;
            ensure!(
                (caps & V4L2_CAP_VIDEO_CAPTURE) != 0 && (caps & V4L2_CAP_STREAMING) != 0,
                "{} ({card}) does not support V4L2 streaming video capture",
                path.display()
            );

            // Discover supported pixel formats and pick the best supported format.
            let mut supported = Vec::new();
            for idx in 0..64u32 {
                let mut desc: V4l2FmtDesc = unsafe { std::mem::zeroed() };
                desc.index = idx;
                desc.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                if xioctl(
                    fd.as_raw_fd(),
                    VIDIOC_ENUM_FMT,
                    (&mut desc as *mut V4l2FmtDesc).cast(),
                )
                .is_err()
                {
                    break;
                }
                supported.push(desc.pixelformat);
            }
            let preferred = [
                V4L2_PIX_FMT_MJPEG,
                V4L2_PIX_FMT_YUYV,
                V4L2_PIX_FMT_NV12,
                V4L2_PIX_FMT_YUV420,
                V4L2_PIX_FMT_RGB24,
                V4L2_PIX_FMT_BGR24,
                V4L2_PIX_FMT_XBGR32,
            ];
            let chosen_fourcc = preferred
                .iter()
                .copied()
                .find(|f| supported.contains(f))
                .or_else(|| {
                    if supported.is_empty() {
                        Some(V4L2_PIX_FMT_YUYV)
                    } else {
                        None
                    }
                })
                .with_context(|| {
                    format!(
                        "{} ({card}) exposes no supported webcam pixel format (YUYV/MJPEG/NV12/YUV420/RGB)",
                        path.display()
                    )
                })?;

            let mut fmt: V4l2Format = unsafe { std::mem::zeroed() };
            fmt.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            fmt.pix.width = req_w;
            fmt.pix.height = req_h;
            fmt.pix.pixelformat = chosen_fourcc;
            fmt.pix.field = V4L2_FIELD_NONE;
            xioctl(fd.as_raw_fd(), VIDIOC_S_FMT, (&mut fmt as *mut V4l2Format).cast())
                .with_context(|| format!("VIDIOC_S_FMT failed for {}", path.display()))?;

            let width = fmt.pix.width.max(2) & !1;
            let height = fmt.pix.height.max(2) & !1;
            let pixel_format = fmt.pix.pixelformat;
            let stride = fmt.pix.bytesperline as usize;

            // Best-effort framerate selection.
            let mut parm: V4l2StreamParm = unsafe { std::mem::zeroed() };
            parm.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            parm.capture.timeperframe = V4l2Fract {
                numerator: 1,
                denominator: req_fps,
            };
            let fps = if xioctl(
                fd.as_raw_fd(),
                VIDIOC_S_PARM,
                (&mut parm as *mut V4l2StreamParm).cast(),
            )
            .is_ok()
                && parm.capture.timeperframe.numerator > 0
                && parm.capture.timeperframe.denominator > 0
            {
                (parm.capture.timeperframe.denominator / parm.capture.timeperframe.numerator)
                    .clamp(MIN_WEBCAM_FPS, MAX_WEBCAM_FPS)
            } else {
                req_fps
            };

            let mut req: V4l2RequestBuffers = unsafe { std::mem::zeroed() };
            req.count = 4;
            req.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            req.memory = V4L2_MEMORY_MMAP;
            xioctl(
                fd.as_raw_fd(),
                VIDIOC_REQBUFS,
                (&mut req as *mut V4l2RequestBuffers).cast(),
            )
            .with_context(|| format!("VIDIOC_REQBUFS failed for {}", path.display()))?;
            ensure!(req.count >= 2, "V4L2 driver returned insufficient buffers ({})", req.count);

            let mut buffers = Vec::with_capacity(req.count as usize);
            for idx in 0..req.count {
                let mut buf: V4l2Buffer = unsafe { std::mem::zeroed() };
                buf.index = idx;
                buf.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                buf.memory = V4L2_MEMORY_MMAP;
                xioctl(
                    fd.as_raw_fd(),
                    VIDIOC_QUERYBUF,
                    (&mut buf as *mut V4l2Buffer).cast(),
                )?;
                let len = buf.length as usize;
                let ptr = unsafe {
                    libc::mmap(
                        ptr::null_mut(),
                        len,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        fd.as_raw_fd(),
                        buf.offset as libc::off_t,
                    )
                };
                ensure!(
                    ptr != libc::MAP_FAILED,
                    "mmap V4L2 buffer {idx} failed: {}",
                    std::io::Error::last_os_error()
                );
                buffers.push(MmapRegion { ptr, len });
                xioctl(fd.as_raw_fd(), VIDIOC_QBUF, (&mut buf as *mut V4l2Buffer).cast())?;
            }

            let mut stream_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            xioctl(
                fd.as_raw_fd(),
                VIDIOC_STREAMON,
                (&mut stream_type as *mut u32).cast(),
            )
            .with_context(|| format!("VIDIOC_STREAMON failed for {}", path.display()))?;

            Ok(Self {
                fd,
                buffers,
                streaming: true,
                width,
                height,
                fps,
                stride,
                pixel_format,
                description: format!("{card} ({}, {driver})", path.display()),
            })
        }

        fn next_frame(&mut self, timeout_ms: i32) -> Result<Option<RawWebcamFrame>> {
            let mut pfd = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    return Ok(None);
                }
                return Err(err.into());
            }
            if rc == 0 {
                return Ok(None);
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                bail!("V4L2 webcam device disconnected");
            }
            let mut buf: V4l2Buffer = unsafe { std::mem::zeroed() };
            buf.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            buf.memory = V4L2_MEMORY_MMAP;
            match xioctl(fd_raw(&self.fd), VIDIOC_DQBUF, (&mut buf as *mut V4l2Buffer).cast()) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e.into()),
            }
            let idx = buf.index as usize;
            let bytesused = (buf.bytesused as usize).min(self.buffers[idx].len);
            let copied = unsafe {
                std::slice::from_raw_parts(self.buffers[idx].ptr.cast::<u8>(), bytesused).to_vec()
            };
            let _ = xioctl(fd_raw(&self.fd), VIDIOC_QBUF, (&mut buf as *mut V4l2Buffer).cast());

            if bytesused == 0 {
                return Ok(None);
            }
            if self.pixel_format == V4L2_PIX_FMT_MJPEG {
                Ok(Some(RawWebcamFrame::Mjpeg(copied)))
            } else if let Some(fmt) = fourcc_to_raw_format(self.pixel_format) {
                Ok(Some(RawWebcamFrame::Pixels {
                    format: fmt,
                    width: self.width,
                    height: self.height,
                    stride: self.stride,
                    data: copied,
                }))
            } else {
                bail!("unsupported V4L2 pixel format 0x{:08x}", self.pixel_format);
            }
        }
    }

    fn fd_raw(fd: &OwnedFd) -> RawFd {
        fd.as_raw_fd()
    }

    impl Drop for V4l2Capture {
        fn drop(&mut self) {
            if self.streaming {
                let mut stream_type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                let _ = xioctl(
                    self.fd.as_raw_fd(),
                    VIDIOC_STREAMOFF,
                    (&mut stream_type as *mut u32).cast(),
                );
                self.streaming = false;
            }
            // Release mmap buffers before closing `self.fd`.
            self.buffers.clear();
        }
    }

    struct V4l2LoopbackOutput {
        fd: OwnedFd,
        format: RawPixelFormat,
        device_path: String,
        description: String,
    }

    impl V4l2LoopbackOutput {
        fn open(path: &Path, width: u32, height: u32) -> Result<Self> {
            let fd = open_v4l2_fd(path, false)?;
            let (driver, card, caps) = v4l2_query_cap(fd.as_raw_fd())
                .with_context(|| format!("VIDIOC_QUERYCAP failed for {}", path.display()))?;
            ensure!(
                (caps & V4L2_CAP_VIDEO_OUTPUT) != 0,
                "{} ({card}, driver={driver}) is not a V4L2 video output / loopback device",
                path.display()
            );

            // Prefer YUV420 (I420), fall back to YUYV if driver requires packed 4:2:2.
            let mut chosen = RawPixelFormat::I420;
            let mut set_ok = false;
            for (raw_fmt, fourcc) in [
                (RawPixelFormat::I420, V4L2_PIX_FMT_YUV420),
                (RawPixelFormat::Yuyv, V4L2_PIX_FMT_YUYV),
                (RawPixelFormat::Rgb24, V4L2_PIX_FMT_RGB24),
            ] {
                let mut fmt: V4l2Format = unsafe { std::mem::zeroed() };
                fmt.type_ = V4L2_BUF_TYPE_VIDEO_OUTPUT;
                fmt.pix.width = width;
                fmt.pix.height = height;
                fmt.pix.pixelformat = fourcc;
                fmt.pix.field = V4L2_FIELD_NONE;
                fmt.pix.bytesperline = raw_fmt.tight_stride(width);
                fmt.pix.sizeimage = raw_fmt.frame_bytes(width, height) as u32;
                if xioctl(fd.as_raw_fd(), VIDIOC_S_FMT, (&mut fmt as *mut V4l2Format).cast())
                    .is_ok()
                {
                    chosen = raw_fmt;
                    set_ok = true;
                    break;
                }
            }
            ensure!(
                set_ok,
                "VIDIOC_S_FMT failed on V4L2 loopback output {}",
                path.display()
            );

            Ok(Self {
                fd,
                format: chosen,
                device_path: path.display().to_string(),
                description: format!("IrohView Webcam ({card}, {})", path.display()),
            })
        }

        fn write_frame(&mut self, bytes: &[u8]) -> Result<()> {
            let mut written = 0usize;
            while written < bytes.len() {
                let n = unsafe {
                    libc::write(
                        self.fd.as_raw_fd(),
                        bytes[written..].as_ptr().cast(),
                        bytes.len() - written,
                    )
                };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err).context("v4l2loopback write failed");
                }
                if n == 0 {
                    bail!("v4l2loopback write returned 0");
                }
                written += n as usize;
            }
            Ok(())
        }
    }

    fn find_v4l2loopback_device(prefer_iroh_label: bool) -> Option<std::path::PathBuf> {
        let mut fallback: Option<std::path::PathBuf> = None;
        for path in list_v4l2_device_paths() {
            let Ok(fd) = open_v4l2_fd(&path, true) else {
                continue;
            };
            let Ok((driver, card, caps)) = v4l2_query_cap(fd.as_raw_fd()) else {
                continue;
            };
            if (caps & V4L2_CAP_VIDEO_OUTPUT) == 0 {
                continue;
            }
            let is_loopback = driver.to_ascii_lowercase().contains("loopback");
            if !is_loopback {
                continue;
            }
            if card.to_ascii_lowercase().contains("iroh") {
                return Some(path);
            }
            if !prefer_iroh_label && fallback.is_none() {
                fallback = Some(path);
            }
        }
        fallback
    }

    // ---- PipeWire dynamic FFI (libpipewire-0.3.so.0) ----

    const PW_ID_CORE: u32 = 0;
    const PW_ID_ANY: u32 = u32::MAX;
    const PW_VERSION_REGISTRY: u32 = 3;
    const PW_VERSION_CORE_EVENTS: u32 = 0;
    const PW_VERSION_REGISTRY_EVENTS: u32 = 0;
    const PW_VERSION_STREAM_EVENTS: u32 = 2;

    const PW_DIRECTION_INPUT: u32 = 0;
    const PW_DIRECTION_OUTPUT: u32 = 1;

    const PW_STREAM_STATE_ERROR: c_int = -1;
    const PW_STREAM_STATE_UNCONNECTED: c_int = 0;
    const PW_STREAM_STATE_CONNECTING: c_int = 1;
    const PW_STREAM_STATE_PAUSED: c_int = 2;
    const PW_STREAM_STATE_STREAMING: c_int = 3;

    fn pw_stream_state_name(state: c_int) -> &'static str {
        match state {
            PW_STREAM_STATE_ERROR => "error",
            PW_STREAM_STATE_UNCONNECTED => "unconnected",
            PW_STREAM_STATE_CONNECTING => "connecting",
            PW_STREAM_STATE_PAUSED => "paused",
            PW_STREAM_STATE_STREAMING => "streaming",
            _ => "unknown",
        }
    }

    const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
    const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;
    const PW_STREAM_FLAG_DRIVER: u32 = 1 << 3;

    const SPA_TYPE_ID: u32 = 3;
    const SPA_TYPE_INT: u32 = 4;
    const SPA_TYPE_RECTANGLE: u32 = 10;
    const SPA_TYPE_FRACTION: u32 = 11;
    const SPA_TYPE_OBJECT: u32 = 15;
    const SPA_TYPE_CHOICE: u32 = 19;

    const SPA_CHOICE_RANGE: u32 = 1;
    const SPA_CHOICE_ENUM: u32 = 3;
    const SPA_CHOICE_FLAGS: u32 = 4;

    const SPA_TYPE_OBJECT_FORMAT: u32 = 262_147;
    const SPA_TYPE_OBJECT_PARAM_BUFFERS: u32 = 262_148;

    const SPA_PARAM_ENUM_FORMAT: u32 = 3;
    const SPA_PARAM_FORMAT: u32 = 4;
    const SPA_PARAM_BUFFERS: u32 = 5;

    const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
    const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
    const SPA_FORMAT_VIDEO_FORMAT: u32 = 131_073;
    const SPA_FORMAT_VIDEO_SIZE: u32 = 131_075;
    const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 131_076;

    const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
    const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;

    const SPA_PARAM_BUFFERS_BUFFERS: u32 = 1;
    const SPA_PARAM_BUFFERS_BLOCKS: u32 = 2;
    const SPA_PARAM_BUFFERS_SIZE: u32 = 3;
    const SPA_PARAM_BUFFERS_STRIDE: u32 = 4;
    const SPA_PARAM_BUFFERS_ALIGN: u32 = 5;
    const SPA_PARAM_BUFFERS_DATA_TYPE: u32 = 6;

    const SPA_DATA_MEM_PTR: u32 = 1;
    const SPA_DATA_MEM_FD: u32 = 2;

    const SPA_CHUNK_FLAG_CORRUPTED: i32 = 1 << 0;

    // Verified against /usr/include/spa-0.2/spa/param/video/raw.h
    const SPA_VIDEO_FORMAT_I420: u32 = 2;
    const SPA_VIDEO_FORMAT_YUY2: u32 = 4;
    const SPA_VIDEO_FORMAT_RGBX: u32 = 7;
    const SPA_VIDEO_FORMAT_BGRX: u32 = 8;
    const SPA_VIDEO_FORMAT_RGBA: u32 = 11;
    const SPA_VIDEO_FORMAT_BGRA: u32 = 12;
    const SPA_VIDEO_FORMAT_RGB: u32 = 15;
    const SPA_VIDEO_FORMAT_BGR: u32 = 16;
    const SPA_VIDEO_FORMAT_NV12: u32 = 23;

    fn spa_to_raw_format(spa_fmt: u32) -> Option<RawPixelFormat> {
        match spa_fmt {
            SPA_VIDEO_FORMAT_I420 => Some(RawPixelFormat::I420),
            SPA_VIDEO_FORMAT_NV12 => Some(RawPixelFormat::Nv12),
            SPA_VIDEO_FORMAT_YUY2 => Some(RawPixelFormat::Yuyv),
            SPA_VIDEO_FORMAT_RGB => Some(RawPixelFormat::Rgb24),
            SPA_VIDEO_FORMAT_BGR => Some(RawPixelFormat::Bgr24),
            SPA_VIDEO_FORMAT_RGBA => Some(RawPixelFormat::Rgba),
            SPA_VIDEO_FORMAT_BGRA => Some(RawPixelFormat::Bgra),
            SPA_VIDEO_FORMAT_RGBX => Some(RawPixelFormat::Rgbx),
            SPA_VIDEO_FORMAT_BGRX => Some(RawPixelFormat::Bgrx),
            _ => None,
        }
    }

    #[repr(C)]
    struct SpaHook {
        link: [*mut c_void; 2],
        cb: [*mut c_void; 2],
        removed: *mut c_void,
        priv_: *mut c_void,
    }

    #[repr(C)]
    struct SpaDictItem {
        key: *const c_char,
        value: *const c_char,
    }

    #[repr(C)]
    struct SpaDict {
        flags: u32,
        n_items: u32,
        items: *const SpaDictItem,
    }

    #[repr(C)]
    struct SpaChunk {
        offset: u32,
        size: u32,
        stride: i32,
        flags: i32,
    }

    #[repr(C)]
    struct SpaData {
        data_type: u32,
        flags: u32,
        fd: i64,
        mapoffset: u32,
        maxsize: u32,
        data: *mut c_void,
        chunk: *mut SpaChunk,
    }

    #[repr(C)]
    struct SpaBuffer {
        n_metas: u32,
        n_datas: u32,
        metas: *mut c_void,
        datas: *mut SpaData,
    }

    #[repr(C)]
    struct PwBuffer {
        buffer: *mut SpaBuffer,
        user_data: *mut c_void,
        size: u64,
        requested: u64,
        time: u64,
    }

    #[repr(C)]
    struct PwCoreEvents {
        version: u32,
        _pad: u32,
        info: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
        done: Option<unsafe extern "C" fn(*mut c_void, u32, c_int)>,
        ping: Option<unsafe extern "C" fn(*mut c_void, u32, c_int)>,
        error: Option<unsafe extern "C" fn(*mut c_void, u32, c_int, c_int, *const c_char)>,
        remove_id: Option<unsafe extern "C" fn(*mut c_void, u32)>,
        bound_id: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
        add_mem: Option<unsafe extern "C" fn(*mut c_void, u32, u32, c_int, u32)>,
        remove_mem: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    }

    #[repr(C)]
    struct PwRegistryEvents {
        version: u32,
        _pad: u32,
        global: Option<
            unsafe extern "C" fn(*mut c_void, u32, u32, *const c_char, u32, *const SpaDict),
        >,
        global_remove: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    }

    #[repr(C)]
    struct PwStreamEvents {
        version: u32,
        _pad: u32,
        destroy: Option<unsafe extern "C" fn(*mut c_void)>,
        state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
        control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
        io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
        param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
        add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
        remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
        process: Option<unsafe extern "C" fn(*mut c_void)>,
        drained: Option<unsafe extern "C" fn(*mut c_void)>,
        command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
        trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
    }

    struct PwLib {
        _lib: *mut c_void,
        init: unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char),
        thread_loop_new: unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void,
        thread_loop_start: unsafe extern "C" fn(*mut c_void) -> c_int,
        thread_loop_stop: unsafe extern "C" fn(*mut c_void),
        thread_loop_lock: unsafe extern "C" fn(*mut c_void),
        thread_loop_unlock: unsafe extern "C" fn(*mut c_void),
        thread_loop_get_loop: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
        thread_loop_destroy: unsafe extern "C" fn(*mut c_void),
        main_loop_new: unsafe extern "C" fn(*const c_void) -> *mut c_void,
        main_loop_get_loop: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
        main_loop_run: unsafe extern "C" fn(*mut c_void) -> c_int,
        main_loop_quit: unsafe extern "C" fn(*mut c_void) -> c_int,
        main_loop_destroy: unsafe extern "C" fn(*mut c_void),
        context_new: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
        context_connect: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
        context_destroy: unsafe extern "C" fn(*mut c_void),
        core_disconnect: unsafe extern "C" fn(*mut c_void) -> c_int,
        core_add_listener:
            unsafe extern "C" fn(*mut c_void, *mut SpaHook, *const PwCoreEvents, *mut c_void) -> c_int,
        core_sync: unsafe extern "C" fn(*mut c_void, u32, c_int) -> c_int,
        core_get_registry: unsafe extern "C" fn(*mut c_void, u32, usize) -> *mut c_void,
        registry_add_listener:
            unsafe extern "C" fn(*mut c_void, *mut SpaHook, *const PwRegistryEvents, *mut c_void) -> c_int,
        proxy_destroy: unsafe extern "C" fn(*mut c_void),
        properties_new: unsafe extern "C" fn(*const c_char, ...) -> *mut c_void,
        properties_set: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
        stream_new: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> *mut c_void,
        stream_add_listener:
            unsafe extern "C" fn(*mut c_void, *mut SpaHook, *const PwStreamEvents, *mut c_void),
        stream_connect: unsafe extern "C" fn(
            *mut c_void,
            u32,
            u32,
            u32,
            *mut *const c_void,
            u32,
        ) -> c_int,
        stream_update_params: unsafe extern "C" fn(*mut c_void, *mut *const c_void, u32) -> c_int,
        stream_dequeue_buffer: unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer,
        stream_queue_buffer: unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int,
        stream_is_driving: unsafe extern "C" fn(*mut c_void) -> bool,
        stream_trigger_process: unsafe extern "C" fn(*mut c_void) -> c_int,
        stream_get_node_id: unsafe extern "C" fn(*mut c_void) -> u32,
        stream_destroy: unsafe extern "C" fn(*mut c_void),
    }

    unsafe impl Send for PwLib {}
    unsafe impl Sync for PwLib {}

    static PW: OnceLock<Result<PwLib, String>> = OnceLock::new();

    fn pw() -> Result<&'static PwLib> {
        let res = PW.get_or_init(|| unsafe {
            let lib = libc::dlopen(
                c"libpipewire-0.3.so.0".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            );
            if lib.is_null() {
                return Err("libpipewire-0.3.so.0 not found".into());
            }
            macro_rules! sym {
                ($name:literal) => {{
                    let p = libc::dlsym(lib, concat!($name, "\0").as_ptr().cast());
                    if p.is_null() {
                        libc::dlclose(lib);
                        return Err(format!("libpipewire-0.3.so.0 missing {}", $name));
                    }
                    std::mem::transmute(p)
                }};
            }
            let api = PwLib {
                _lib: lib,
                init: sym!("pw_init"),
                thread_loop_new: sym!("pw_thread_loop_new"),
                thread_loop_start: sym!("pw_thread_loop_start"),
                thread_loop_stop: sym!("pw_thread_loop_stop"),
                thread_loop_lock: sym!("pw_thread_loop_lock"),
                thread_loop_unlock: sym!("pw_thread_loop_unlock"),
                thread_loop_get_loop: sym!("pw_thread_loop_get_loop"),
                thread_loop_destroy: sym!("pw_thread_loop_destroy"),
                main_loop_new: sym!("pw_main_loop_new"),
                main_loop_get_loop: sym!("pw_main_loop_get_loop"),
                main_loop_run: sym!("pw_main_loop_run"),
                main_loop_quit: sym!("pw_main_loop_quit"),
                main_loop_destroy: sym!("pw_main_loop_destroy"),
                context_new: sym!("pw_context_new"),
                context_connect: sym!("pw_context_connect"),
                context_destroy: sym!("pw_context_destroy"),
                core_disconnect: sym!("pw_core_disconnect"),
                core_add_listener: sym!("pw_core_add_listener"),
                core_sync: sym!("pw_core_sync"),
                core_get_registry: sym!("pw_core_get_registry"),
                registry_add_listener: sym!("pw_registry_add_listener"),
                proxy_destroy: sym!("pw_proxy_destroy"),
                properties_new: sym!("pw_properties_new"),
                properties_set: sym!("pw_properties_set"),
                stream_new: sym!("pw_stream_new"),
                stream_add_listener: sym!("pw_stream_add_listener"),
                stream_connect: sym!("pw_stream_connect"),
                stream_update_params: sym!("pw_stream_update_params"),
                stream_dequeue_buffer: sym!("pw_stream_dequeue_buffer"),
                stream_queue_buffer: sym!("pw_stream_queue_buffer"),
                stream_is_driving: sym!("pw_stream_is_driving"),
                stream_trigger_process: sym!("pw_stream_trigger_process"),
                stream_get_node_id: sym!("pw_stream_get_node_id"),
                stream_destroy: sym!("pw_stream_destroy"),
            };
            (api.init)(ptr::null_mut(), ptr::null_mut());
            Ok(api)
        });
        match res {
            Ok(lib) => Ok(lib),
            Err(e) => bail!("{e}"),
        }
    }

    struct PodBuf {
        words: Vec<u32>,
    }

    impl PodBuf {
        fn new() -> Self {
            Self {
                words: Vec::with_capacity(128),
            }
        }
        fn pad8(&mut self) {
            if !self.words.len().is_multiple_of(2) {
                self.words.push(0);
            }
        }
        fn push_u32(&mut self, v: u32) {
            self.words.push(v);
        }
        fn begin_object(&mut self, obj_type: u32, id: u32) -> usize {
            let size_idx = self.words.len();
            self.push_u32(0);
            self.push_u32(SPA_TYPE_OBJECT);
            self.push_u32(obj_type);
            self.push_u32(id);
            size_idx
        }
        fn end_object(&mut self, size_idx: usize) {
            let body_bytes = (self.words.len() - (size_idx + 2)) * 4;
            self.words[size_idx] = body_bytes as u32;
            self.pad8();
        }
        fn prop_id(&mut self, key: u32, val: u32) {
            self.push_u32(key);
            self.push_u32(0);
            self.push_u32(4);
            self.push_u32(SPA_TYPE_ID);
            self.push_u32(val);
            self.pad8();
        }
        fn prop_int(&mut self, key: u32, val: i32) {
            self.push_u32(key);
            self.push_u32(0);
            self.push_u32(4);
            self.push_u32(SPA_TYPE_INT);
            self.push_u32(val as u32);
            self.pad8();
        }
        fn prop_rect(&mut self, key: u32, w: u32, h: u32) {
            self.push_u32(key);
            self.push_u32(0);
            self.push_u32(8);
            self.push_u32(SPA_TYPE_RECTANGLE);
            self.push_u32(w);
            self.push_u32(h);
            self.pad8();
        }
        fn prop_enum_ids(&mut self, key: u32, vals: &[u32]) {
            self.push_u32(key);
            self.push_u32(0);
            let body_bytes = 16 + vals.len() * 4;
            self.push_u32(body_bytes as u32);
            self.push_u32(SPA_TYPE_CHOICE);
            self.push_u32(SPA_CHOICE_ENUM);
            self.push_u32(0);
            self.push_u32(4);
            self.push_u32(SPA_TYPE_ID);
            for &v in vals {
                self.push_u32(v);
            }
            self.pad8();
        }
        fn prop_flags_int(&mut self, key: u32, mask: i32) {
            self.push_u32(key);
            self.push_u32(0);
            self.push_u32(20);
            self.push_u32(SPA_TYPE_CHOICE);
            self.push_u32(SPA_CHOICE_FLAGS);
            self.push_u32(0);
            self.push_u32(4);
            self.push_u32(SPA_TYPE_INT);
            self.push_u32(mask as u32);
            self.pad8();
        }
        fn prop_range_int(&mut self, key: u32, def: i32, min: i32, max: i32) {
            self.push_u32(key);
            self.push_u32(0);
            self.push_u32(28);
            self.push_u32(SPA_TYPE_CHOICE);
            self.push_u32(SPA_CHOICE_RANGE);
            self.push_u32(0);
            self.push_u32(4);
            self.push_u32(SPA_TYPE_INT);
            self.push_u32(def as u32);
            self.push_u32(min as u32);
            self.push_u32(max as u32);
            self.pad8();
        }
        fn prop_range_rect(&mut self, key: u32, def: (u32, u32), min: (u32, u32), max: (u32, u32)) {
            self.push_u32(key);
            self.push_u32(0);
            self.push_u32(40);
            self.push_u32(SPA_TYPE_CHOICE);
            self.push_u32(SPA_CHOICE_RANGE);
            self.push_u32(0);
            self.push_u32(8);
            self.push_u32(SPA_TYPE_RECTANGLE);
            for (w, h) in [def, min, max] {
                self.push_u32(w);
                self.push_u32(h);
            }
            self.pad8();
        }
        fn prop_range_frac(&mut self, key: u32, def: (u32, u32), min: (u32, u32), max: (u32, u32)) {
            self.push_u32(key);
            self.push_u32(0);
            self.push_u32(40);
            self.push_u32(SPA_TYPE_CHOICE);
            self.push_u32(SPA_CHOICE_RANGE);
            self.push_u32(0);
            self.push_u32(8);
            self.push_u32(SPA_TYPE_FRACTION);
            for (n, d) in [def, min, max] {
                self.push_u32(n);
                self.push_u32(d);
            }
            self.pad8();
        }
        fn as_ptr(&self) -> *const c_void {
            self.words.as_ptr().cast()
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct PwVideoFormat {
        raw_format: RawPixelFormat,
        width: u32,
        height: u32,
        fps: u32,
    }

    unsafe fn parse_video_format_pod(pod: *const c_void) -> Option<PwVideoFormat> {
        if pod.is_null() {
            return None;
        }
        let header = unsafe { std::slice::from_raw_parts(pod.cast::<u32>(), 4) };
        let body_size = header[0] as usize;
        let pod_type = header[1];
        if pod_type != SPA_TYPE_OBJECT || body_size < 8 {
            return None;
        }
        let total_words = (8 + body_size) / 4;
        let data = unsafe { std::slice::from_raw_parts(pod.cast::<u32>(), total_words) };
        let mut spa_fmt: Option<u32> = None;
        let mut width = 0u32;
        let mut height = 0u32;
        let mut fps = DEFAULT_WEBCAM_FPS;
        let mut idx = 4usize;
        while idx + 4 <= data.len() {
            let key = data[idx];
            let val_size = data[idx + 2] as usize;
            let val_type = data[idx + 3];
            let val_start = idx + 4;
            let val_words = val_size.div_ceil(4);
            let padded_words = (val_words + 1) & !1;
            if val_start + val_words > data.len() {
                break;
            }
            match key {
                SPA_FORMAT_VIDEO_FORMAT => {
                    if val_type == SPA_TYPE_ID && val_words >= 1 {
                        spa_fmt = Some(data[val_start]);
                    } else if val_type == SPA_TYPE_CHOICE && val_words >= 5 {
                        spa_fmt = Some(data[val_start + 4]);
                    }
                }
                SPA_FORMAT_VIDEO_SIZE => {
                    if val_type == SPA_TYPE_RECTANGLE && val_words >= 2 {
                        width = data[val_start];
                        height = data[val_start + 1];
                    } else if val_type == SPA_TYPE_CHOICE && val_words >= 6 {
                        width = data[val_start + 4];
                        height = data[val_start + 5];
                    }
                }
                SPA_FORMAT_VIDEO_FRAMERATE => {
                    let (num, den) = if val_type == SPA_TYPE_FRACTION && val_words >= 2 {
                        (data[val_start], data[val_start + 1])
                    } else if val_type == SPA_TYPE_CHOICE && val_words >= 6 {
                        (data[val_start + 4], data[val_start + 5])
                    } else {
                        (0, 0)
                    };
                    if num > 0 && den > 0 {
                        fps = (num / den).clamp(MIN_WEBCAM_FPS, MAX_WEBCAM_FPS);
                    }
                }
                _ => (),
            }
            idx = val_start + padded_words;
        }
        let raw_format = spa_fmt.and_then(spa_to_raw_format)?;
        if width == 0 || height == 0 {
            return None;
        }
        Some(PwVideoFormat {
            raw_format,
            width,
            height,
            fps,
        })
    }

    #[derive(Clone, Debug)]
    pub(super) struct PipeWireVideoNode {
        pub id: u32,
        pub name: String,
        pub description: String,
        pub serial: String,
    }

    unsafe fn spa_dict_get<'a>(dict: *const SpaDict, key: &str) -> Option<&'a str> {
        if dict.is_null() {
            return None;
        }
        let d = unsafe { &*dict };
        if d.items.is_null() || d.n_items == 0 {
            return None;
        }
        let items = unsafe { std::slice::from_raw_parts(d.items, d.n_items as usize) };
        for item in items {
            if item.key.is_null() || item.value.is_null() {
                continue;
            }
            if let Ok(k) = unsafe { CStr::from_ptr(item.key) }.to_str()
                && k == key
            {
                return unsafe { CStr::from_ptr(item.value) }.to_str().ok();
            }
        }
        None
    }

    /// Snapshot all currently registered PipeWire `Video/Source` nodes using a short-lived
    /// `pw_main_loop` + `pw_core_sync` roundtrip.
    pub(super) fn list_pipewire_video_sources() -> Result<Vec<PipeWireVideoNode>> {
        let api = pw()?;
        struct ProbeState {
            api: &'static PwLib,
            main_loop: *mut c_void,
            sync_seq: c_int,
            nodes: Vec<PipeWireVideoNode>,
            error: Option<String>,
        }
        unsafe extern "C" fn on_global(
            data: *mut c_void,
            id: u32,
            _perms: u32,
            type_: *const c_char,
            _version: u32,
            props: *const SpaDict,
        ) {
            let st = unsafe { &mut *data.cast::<ProbeState>() };
            if type_.is_null() {
                return;
            }
            let Ok(ty) = unsafe { CStr::from_ptr(type_) }.to_str() else {
                return;
            };
            if ty != "PipeWire:Interface:Node" {
                return;
            }
            let media_class = unsafe { spa_dict_get(props, "media.class") }.unwrap_or("");
            if media_class != "Video/Source" {
                return;
            }
            let name = unsafe { spa_dict_get(props, "node.name") }
                .unwrap_or("")
                .to_owned();
            let description = unsafe { spa_dict_get(props, "node.description") }
                .or_else(|| unsafe { spa_dict_get(props, "node.nick") })
                .unwrap_or(&name)
                .to_owned();
            let serial = unsafe { spa_dict_get(props, "object.serial") }
                .unwrap_or("")
                .to_owned();
            st.nodes.push(PipeWireVideoNode {
                id,
                name,
                description,
                serial,
            });
        }
        unsafe extern "C" fn on_done(data: *mut c_void, id: u32, seq: c_int) {
            let st = unsafe { &mut *data.cast::<ProbeState>() };
            if id == PW_ID_CORE && seq == st.sync_seq {
                unsafe {
                    (st.api.main_loop_quit)(st.main_loop);
                }
            }
        }
        unsafe extern "C" fn on_error(
            data: *mut c_void,
            _id: u32,
            _seq: c_int,
            _res: c_int,
            msg: *const c_char,
        ) {
            let st = unsafe { &mut *data.cast::<ProbeState>() };
            let text = if msg.is_null() {
                "PipeWire core error".into()
            } else {
                unsafe { CStr::from_ptr(msg) }.to_string_lossy().into_owned()
            };
            st.error = Some(text);
            unsafe {
                (st.api.main_loop_quit)(st.main_loop);
            }
        }

        unsafe {
            let main_loop = (api.main_loop_new)(ptr::null());
            ensure!(!main_loop.is_null(), "pw_main_loop_new failed");
            let loop_ptr = (api.main_loop_get_loop)(main_loop);
            let context = (api.context_new)(loop_ptr, ptr::null_mut(), 0);
            if context.is_null() {
                (api.main_loop_destroy)(main_loop);
                bail!("pw_context_new failed");
            }
            let core = (api.context_connect)(context, ptr::null_mut(), 0);
            if core.is_null() {
                (api.context_destroy)(context);
                (api.main_loop_destroy)(main_loop);
                bail!("cannot connect to PipeWire daemon");
            }
            let registry = (api.core_get_registry)(core, PW_VERSION_REGISTRY, 0);
            if registry.is_null() {
                (api.core_disconnect)(core);
                (api.context_destroy)(context);
                (api.main_loop_destroy)(main_loop);
                bail!("pw_core_get_registry failed");
            }

            let mut state = ProbeState {
                api,
                main_loop,
                sync_seq: 0,
                nodes: Vec::new(),
                error: None,
            };
            let core_events = PwCoreEvents {
                version: PW_VERSION_CORE_EVENTS,
                _pad: 0,
                info: None,
                done: Some(on_done),
                ping: None,
                error: Some(on_error),
                remove_id: None,
                bound_id: None,
                add_mem: None,
                remove_mem: None,
            };
            let reg_events = PwRegistryEvents {
                version: PW_VERSION_REGISTRY_EVENTS,
                _pad: 0,
                global: Some(on_global),
                global_remove: None,
            };
            let mut core_hook: SpaHook = std::mem::zeroed();
            let mut reg_hook: SpaHook = std::mem::zeroed();
            (api.core_add_listener)(
                core,
                &mut core_hook,
                &core_events,
                (&mut state as *mut ProbeState).cast(),
            );
            (api.registry_add_listener)(
                registry,
                &mut reg_hook,
                &reg_events,
                (&mut state as *mut ProbeState).cast(),
            );
            state.sync_seq = (api.core_sync)(core, PW_ID_CORE, 0);
            (api.main_loop_run)(main_loop);

            (api.proxy_destroy)(registry);
            (api.core_disconnect)(core);
            (api.context_destroy)(context);
            (api.main_loop_destroy)(main_loop);

            if let Some(err) = state.error {
                bail!("{err}");
            }
            Ok(state.nodes)
        }
    }

    fn set_prop(api: &PwLib, props: *mut c_void, key: &CStr, val: &str) {
        if let Ok(c_val) = CString::new(val) {
            unsafe {
                (api.properties_set)(props, key.as_ptr(), c_val.as_ptr());
            }
        }
    }

    // ---- PipeWire Webcam Capture (viewer input stream) ----

    struct PwCaptureInner {
        api: &'static PwLib,
        stream: *mut c_void,
        state: AtomicI32,
        format: Mutex<Option<PwVideoFormat>>,
        latest: Mutex<Option<RawWebcamFrame>>,
        cvar: Condvar,
        error: Mutex<Option<String>>,
    }

    unsafe impl Send for PwCaptureInner {}
    unsafe impl Sync for PwCaptureInner {}

    unsafe extern "C" fn capture_on_state_changed(
        data: *mut c_void,
        _old: c_int,
        new_state: c_int,
        err: *const c_char,
    ) {
        let st = unsafe { &*data.cast::<PwCaptureInner>() };
        st.state.store(new_state, Ordering::Release);
        if new_state == PW_STREAM_STATE_ERROR {
            let msg = if err.is_null() {
                "PipeWire webcam capture stream error".into()
            } else {
                unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned()
            };
            *st.error.lock().unwrap() = Some(msg);
            st.cvar.notify_all();
        }
    }

    unsafe extern "C" fn capture_on_param_changed(
        data: *mut c_void,
        id: u32,
        param: *const c_void,
    ) {
        if id != SPA_PARAM_FORMAT || param.is_null() {
            return;
        }
        let st = unsafe { &*data.cast::<PwCaptureInner>() };
        let Some(fmt) = (unsafe { parse_video_format_pod(param) }) else {
            return;
        };
        *st.format.lock().unwrap() = Some(fmt);
        let mut buf_pod = PodBuf::new();
        let obj = buf_pod.begin_object(SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS);
        buf_pod.prop_range_int(SPA_PARAM_BUFFERS_BUFFERS, 4, 2, 8);
        buf_pod.prop_flags_int(
            SPA_PARAM_BUFFERS_DATA_TYPE,
            (1 << SPA_DATA_MEM_FD) | (1 << SPA_DATA_MEM_PTR),
        );
        buf_pod.end_object(obj);
        let mut params = [buf_pod.as_ptr()];
        unsafe {
            (st.api.stream_update_params)(st.stream, params.as_mut_ptr(), 1);
        }
        st.cvar.notify_all();
    }

    unsafe extern "C" fn capture_on_process(data: *mut c_void) {
        let st = unsafe { &*data.cast::<PwCaptureInner>() };
        let mut newest: *mut PwBuffer = ptr::null_mut();
        loop {
            let b = unsafe { (st.api.stream_dequeue_buffer)(st.stream) };
            if b.is_null() {
                break;
            }
            if !newest.is_null() {
                unsafe {
                    (st.api.stream_queue_buffer)(st.stream, newest);
                }
            }
            newest = b;
        }
        if newest.is_null() {
            return;
        }
        let fmt_opt = *st.format.lock().unwrap();
        if let Some(fmt) = fmt_opt {
            let spa_buf = unsafe { (*newest).buffer };
            if !spa_buf.is_null() {
                let n_datas = unsafe { (*spa_buf).n_datas } as usize;
                let datas = if n_datas > 0 && !unsafe { (*spa_buf).datas }.is_null() {
                    unsafe { std::slice::from_raw_parts((*spa_buf).datas, n_datas) }
                } else {
                    &[]
                };
                let read_plane = |d: &SpaData, row_bytes: usize, rows: usize, dst: &mut Vec<u8>| -> bool {
                    if d.data.is_null() || d.chunk.is_null() {
                        return false;
                    }
                    let chunk = unsafe { &*d.chunk };
                    if (chunk.flags & SPA_CHUNK_FLAG_CORRUPTED) != 0 || chunk.size == 0 {
                        return false;
                    }
                    let offset = chunk.offset as usize;
                    let size = chunk.size as usize;
                    let maxsize = d.maxsize as usize;
                    if offset + size > maxsize {
                        return false;
                    }
                    let stride = if chunk.stride > 0 {
                        chunk.stride as usize
                    } else {
                        row_bytes
                    };
                    if stride < row_bytes || size < stride * rows.saturating_sub(1) + row_bytes {
                        return false;
                    }
                    let src = unsafe {
                        std::slice::from_raw_parts(d.data.cast::<u8>().add(offset), size)
                    };
                    for r in 0..rows {
                        dst.extend_from_slice(&src[r * stride..r * stride + row_bytes]);
                    }
                    true
                };

                let w = fmt.width as usize;
                let h = fmt.height as usize;
                let captured = if fmt.raw_format == RawPixelFormat::I420 && datas.len() >= 3 {
                    let mut packed = Vec::with_capacity(fmt.raw_format.frame_bytes(fmt.width, fmt.height));
                    if read_plane(&datas[0], w, h, &mut packed)
                        && read_plane(&datas[1], w / 2, h / 2, &mut packed)
                        && read_plane(&datas[2], w / 2, h / 2, &mut packed)
                    {
                        Some((w, packed))
                    } else {
                        None
                    }
                } else if fmt.raw_format == RawPixelFormat::Nv12 && datas.len() >= 2 {
                    let mut packed = Vec::with_capacity(fmt.raw_format.frame_bytes(fmt.width, fmt.height));
                    if read_plane(&datas[0], w, h, &mut packed)
                        && read_plane(&datas[1], w, h / 2, &mut packed)
                    {
                        Some((w, packed))
                    } else {
                        None
                    }
                } else if let Some(d0) = datas.first()
                    && !d0.data.is_null()
                    && !d0.chunk.is_null()
                {
                    let chunk = unsafe { &*d0.chunk };
                    if (chunk.flags & SPA_CHUNK_FLAG_CORRUPTED) == 0 && chunk.size > 0 {
                        let offset = chunk.offset as usize;
                        let size = chunk.size as usize;
                        let maxsize = d0.maxsize as usize;
                        if offset + size <= maxsize {
                            let bytes = unsafe {
                                std::slice::from_raw_parts(
                                    d0.data.cast::<u8>().add(offset),
                                    size,
                                )
                            };
                            let stride = if chunk.stride > 0 {
                                chunk.stride as usize
                            } else {
                                fmt.raw_format.tight_stride(fmt.width) as usize
                            };
                            Some((stride, bytes.to_vec()))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some((stride, data)) = captured {
                    *st.latest.lock().unwrap() = Some(RawWebcamFrame::Pixels {
                        format: fmt.raw_format,
                        width: fmt.width,
                        height: fmt.height,
                        stride,
                        data,
                    });
                    st.cvar.notify_all();
                }
            }
        }
        unsafe {
            (st.api.stream_queue_buffer)(st.stream, newest);
        }
    }

    struct PipeWireWebcamCapture {
        api: &'static PwLib,
        thread_loop: *mut c_void,
        context: *mut c_void,
        core: *mut c_void,
        stream: *mut c_void,
        _hook: Box<SpaHook>,
        _events: Box<PwStreamEvents>,
        inner: *mut PwCaptureInner,
        width: u32,
        height: u32,
        fps: u32,
        description: String,
    }

    unsafe impl Send for PipeWireWebcamCapture {}

    impl PipeWireWebcamCapture {
        fn open(target: Option<&str>, req_w: u32, req_h: u32, req_fps: u32) -> Result<Self> {
            let api = pw()?;
            let nodes = list_pipewire_video_sources()?;
            let chosen = if let Some(q) = target.map(str::trim).filter(|s| !s.is_empty() && *s != "auto") {
                nodes
                    .iter()
                    .find(|n| {
                        n.name == q
                            || n.serial == q
                            || n.id.to_string() == q
                            || n.description.eq_ignore_ascii_case(q)
                    })
                    .or_else(|| {
                        let ql = q.to_ascii_lowercase();
                        nodes.iter().find(|n| {
                            n.name.to_ascii_lowercase().contains(&ql)
                                || n.description.to_ascii_lowercase().contains(&ql)
                        })
                    })
                    .cloned()
                    .with_context(|| {
                        let avail: Vec<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
                        format!(
                            "PipeWire webcam source '{q}' not found among Video/Source nodes: [{}]",
                            avail.join(", ")
                        )
                    })?
            } else {
                nodes
                    .into_iter()
                    .find(|n| !n.name.starts_with("iroh_view_webcam"))
                    .context("no PipeWire Video/Source webcam node found")?
            };

            unsafe {
                let thread_loop = (api.thread_loop_new)(c"iroh-view-cam-cap".as_ptr(), ptr::null());
                ensure!(!thread_loop.is_null(), "pw_thread_loop_new failed");
                let loop_ptr = (api.thread_loop_get_loop)(thread_loop);
                let context = (api.context_new)(loop_ptr, ptr::null_mut(), 0);
                if context.is_null() {
                    (api.thread_loop_destroy)(thread_loop);
                    bail!("pw_context_new failed");
                }
                let core = (api.context_connect)(context, ptr::null_mut(), 0);
                if core.is_null() {
                    (api.context_destroy)(context);
                    (api.thread_loop_destroy)(thread_loop);
                    bail!("pw_context_connect failed");
                }

                let props = (api.properties_new)(ptr::null());
                set_prop(api, props, c"application.name", "iroh-view");
                set_prop(api, props, c"media.type", "Video");
                set_prop(api, props, c"media.category", "Capture");
                set_prop(api, props, c"media.role", "Camera");
                let target_key = if !chosen.name.is_empty() {
                    chosen.name.as_str()
                } else {
                    chosen.serial.as_str()
                };
                if !target_key.is_empty() {
                    set_prop(api, props, c"target.object", target_key);
                }
                let stream = (api.stream_new)(core, c"iroh-view-webcam-capture".as_ptr(), props);
                if stream.is_null() {
                    (api.core_disconnect)(core);
                    (api.context_destroy)(context);
                    (api.thread_loop_destroy)(thread_loop);
                    bail!("pw_stream_new failed");
                }

                let inner = Box::into_raw(Box::new(PwCaptureInner {
                    api,
                    stream,
                    state: AtomicI32::new(PW_STREAM_STATE_UNCONNECTED),
                    format: Mutex::new(None),
                    latest: Mutex::new(None),
                    cvar: Condvar::new(),
                    error: Mutex::new(None),
                }));
                let mut hook = Box::new(std::mem::zeroed::<SpaHook>());
                let events = Box::new(PwStreamEvents {
                    version: PW_VERSION_STREAM_EVENTS,
                    _pad: 0,
                    destroy: None,
                    state_changed: Some(capture_on_state_changed),
                    control_info: None,
                    io_changed: None,
                    param_changed: Some(capture_on_param_changed),
                    add_buffer: None,
                    remove_buffer: None,
                    process: Some(capture_on_process),
                    drained: None,
                    command: None,
                    trigger_done: None,
                });
                (api.stream_add_listener)(stream, hook.as_mut(), events.as_ref(), inner.cast());

                let mut fmt_pod = PodBuf::new();
                let obj = fmt_pod.begin_object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT);
                fmt_pod.prop_id(SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
                fmt_pod.prop_id(SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
                fmt_pod.prop_enum_ids(
                    SPA_FORMAT_VIDEO_FORMAT,
                    &[
                        SPA_VIDEO_FORMAT_I420,
                        SPA_VIDEO_FORMAT_I420,
                        SPA_VIDEO_FORMAT_NV12,
                        SPA_VIDEO_FORMAT_YUY2,
                        SPA_VIDEO_FORMAT_BGRX,
                        SPA_VIDEO_FORMAT_RGBX,
                        SPA_VIDEO_FORMAT_BGRA,
                        SPA_VIDEO_FORMAT_RGBA,
                        SPA_VIDEO_FORMAT_RGB,
                        SPA_VIDEO_FORMAT_BGR,
                    ],
                );
                fmt_pod.prop_range_rect(
                    SPA_FORMAT_VIDEO_SIZE,
                    (req_w, req_h),
                    (MIN_WEBCAM_DIM, MIN_WEBCAM_DIM),
                    (MAX_WEBCAM_DIM, MAX_WEBCAM_DIM),
                );
                fmt_pod.prop_range_frac(
                    SPA_FORMAT_VIDEO_FRAMERATE,
                    (req_fps, 1),
                    (0, 1),
                    (MAX_WEBCAM_FPS, 1),
                );
                fmt_pod.end_object(obj);

                let mut params = [fmt_pod.as_ptr()];
                let rc = (api.stream_connect)(
                    stream,
                    PW_DIRECTION_INPUT,
                    PW_ID_ANY,
                    PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
                    params.as_mut_ptr(),
                    1,
                );
                let mut cap = Self {
                    api,
                    thread_loop,
                    context,
                    core,
                    stream,
                    _hook: hook,
                    _events: events,
                    inner,
                    width: req_w,
                    height: req_h,
                    fps: req_fps,
                    description: format!("{} (PipeWire:{})", chosen.description, chosen.name),
                };
                if rc < 0 {
                    bail!("pw_stream_connect(webcam capture) failed ({rc})");
                }
                ensure!(
                    (api.thread_loop_start)(thread_loop) == 0,
                    "pw_thread_loop_start failed"
                );

                // Wait for format negotiation so caller receives accurate (width, height, fps).
                let st = &*cap.inner;
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut guard = st.format.lock().unwrap();
                while guard.is_none() {
                    if let Some(err) = st.error.lock().unwrap().clone() {
                        bail!("{err}");
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        let state = pw_stream_state_name(st.state.load(Ordering::Acquire));
                        bail!(
                            "timed out waiting for PipeWire webcam '{}' to negotiate format (state={state})",
                            chosen.name
                        );
                    }
                    let (g, _) = st.cvar.wait_timeout(guard, rem).unwrap();
                    guard = g;
                }
                let negotiated = guard.unwrap();
                drop(guard);
                cap.width = negotiated.width & !1;
                cap.height = negotiated.height & !1;
                cap.fps = negotiated.fps.clamp(MIN_WEBCAM_FPS, MAX_WEBCAM_FPS);
                Ok(cap)
            }
        }

        fn next_frame(&mut self, timeout: Duration) -> Result<Option<RawWebcamFrame>> {
            let st = unsafe { &*self.inner };
            if let Some(err) = st.error.lock().unwrap().clone() {
                bail!("{err}");
            }
            let mut guard = st.latest.lock().unwrap();
            if let Some(frame) = guard.take() {
                return Ok(Some(frame));
            }
            let (mut g, _) = st.cvar.wait_timeout(guard, timeout).unwrap();
            if let Some(err) = st.error.lock().unwrap().clone() {
                bail!("{err}");
            }
            Ok(g.take())
        }
    }

    impl Drop for PipeWireWebcamCapture {
        fn drop(&mut self) {
            unsafe {
                (self.api.thread_loop_stop)(self.thread_loop);
                (self.api.stream_destroy)(self.stream);
                (self.api.core_disconnect)(self.core);
                (self.api.context_destroy)(self.context);
                (self.api.thread_loop_destroy)(self.thread_loop);
                drop(Box::from_raw(self.inner));
            }
        }
    }

    // ---- PipeWire Virtual Webcam (host Video/Source output stream) ----

    struct PwVirtualFrameBuf {
        format: RawPixelFormat,
        data: Vec<u8>,
        has_frame: bool,
    }

    struct PwVirtualInner {
        api: &'static PwLib,
        stream: *mut c_void,
        width: u32,
        height: u32,
        state: AtomicI32,
        streaming: AtomicBool,
        delivered_frames: AtomicU64,
        negotiated_format: Mutex<RawPixelFormat>,
        frame_buf: Mutex<PwVirtualFrameBuf>,
        error: Mutex<Option<String>>,
    }

    unsafe impl Send for PwVirtualInner {}
    unsafe impl Sync for PwVirtualInner {}

    unsafe extern "C" fn vcam_on_state_changed(
        data: *mut c_void,
        _old: c_int,
        new_state: c_int,
        err: *const c_char,
    ) {
        let st = unsafe { &*data.cast::<PwVirtualInner>() };
        st.state.store(new_state, Ordering::Release);
        let is_streaming = new_state == PW_STREAM_STATE_STREAMING;
        st.streaming.store(is_streaming, Ordering::Release);
        if new_state == PW_STREAM_STATE_ERROR {
            let msg = if err.is_null() {
                "PipeWire virtual webcam stream error".into()
            } else {
                unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned()
            };
            *st.error.lock().unwrap() = Some(msg);
            return;
        }
        // Immediately trigger a graph cycle if a decoded frame was already published before
        // this consumer transitioned the driver stream into STREAMING (prevents lost wakeups
        // and blank initial frames when consumers attach between incoming frames).
        if is_streaming
            && st.frame_buf.lock().unwrap().has_frame
            && unsafe { (st.api.stream_is_driving)(st.stream) }
        {
            let _ = unsafe { (st.api.stream_trigger_process)(st.stream) };
        }
    }

    unsafe extern "C" fn vcam_on_param_changed(
        data: *mut c_void,
        id: u32,
        param: *const c_void,
    ) {
        if id != SPA_PARAM_FORMAT || param.is_null() {
            return;
        }
        let st = unsafe { &*data.cast::<PwVirtualInner>() };
        let Some(fmt) = (unsafe { parse_video_format_pod(param) }) else {
            return;
        };
        *st.negotiated_format.lock().unwrap() = fmt.raw_format;
        let stride = fmt.raw_format.tight_stride(st.width) as i32;
        let size = fmt.raw_format.frame_bytes(st.width, st.height) as i32;
        let mut buf_pod = PodBuf::new();
        let obj = buf_pod.begin_object(SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS);
        buf_pod.prop_range_int(SPA_PARAM_BUFFERS_BUFFERS, 4, 2, 8);
        buf_pod.prop_int(SPA_PARAM_BUFFERS_BLOCKS, 1);
        buf_pod.prop_int(SPA_PARAM_BUFFERS_SIZE, size);
        buf_pod.prop_int(SPA_PARAM_BUFFERS_STRIDE, stride);
        buf_pod.prop_int(SPA_PARAM_BUFFERS_ALIGN, 16);
        buf_pod.prop_flags_int(
            SPA_PARAM_BUFFERS_DATA_TYPE,
            (1 << SPA_DATA_MEM_FD) | (1 << SPA_DATA_MEM_PTR),
        );
        buf_pod.end_object(obj);
        let mut params = [buf_pod.as_ptr()];
        unsafe {
            (st.api.stream_update_params)(st.stream, params.as_mut_ptr(), 1);
        }
    }

    unsafe extern "C" fn vcam_on_process(data: *mut c_void) {
        let st = unsafe { &*data.cast::<PwVirtualInner>() };
        let buf = unsafe { (st.api.stream_dequeue_buffer)(st.stream) };
        if buf.is_null() {
            return;
        }
        let spa_buf = unsafe { (*buf).buffer };
        if !spa_buf.is_null() && unsafe { (*spa_buf).n_datas } >= 1 {
            let d0 = unsafe { &mut *(*spa_buf).datas };
            if !d0.data.is_null() && !d0.chunk.is_null() {
                let fmt = *st.negotiated_format.lock().unwrap();
                let stride = fmt.tight_stride(st.width) as i32;
                let expected = fmt.frame_bytes(st.width, st.height);
                let maxsize = d0.maxsize as usize;
                let dst = unsafe {
                    std::slice::from_raw_parts_mut(d0.data.cast::<u8>(), expected.min(maxsize))
                };
                {
                    let guard = st.frame_buf.lock().unwrap();
                    if guard.format == fmt && guard.data.len() >= dst.len() {
                        dst.copy_from_slice(&guard.data[..dst.len()]);
                    } else {
                        let mut black = Vec::new();
                        fill_black_frame(fmt, st.width, st.height, &mut black);
                        let n = dst.len().min(black.len());
                        dst[..n].copy_from_slice(&black[..n]);
                    }
                }
                let chunk = unsafe { &mut *d0.chunk };
                chunk.offset = 0;
                chunk.stride = stride;
                chunk.size = dst.len() as u32;
                chunk.flags = 0;
                st.delivered_frames.fetch_add(1, Ordering::Relaxed);
            }
        }
        unsafe {
            (st.api.stream_queue_buffer)(st.stream, buf);
        }
    }

    struct PipeWireVirtualWebcam {
        api: &'static PwLib,
        thread_loop: *mut c_void,
        context: *mut c_void,
        core: *mut c_void,
        stream: *mut c_void,
        _hook: Box<SpaHook>,
        _events: Box<PwStreamEvents>,
        inner: *mut PwVirtualInner,
        node_name: String,
        description: String,
    }

    unsafe impl Send for PipeWireVirtualWebcam {}

    impl PipeWireVirtualWebcam {
        fn new(width: u32, height: u32, fps: u32) -> Result<Self> {
            let api = pw()?;
            let pid = std::process::id();
            let instance = VIRTUAL_WEBCAM_COUNTER.fetch_add(1, Ordering::Relaxed);
            let node_name = format!("iroh_view_webcam_{pid}_{instance}");
            let description = "IrohView Webcam".to_owned();

            unsafe {
                let thread_loop = (api.thread_loop_new)(c"iroh-view-vcam".as_ptr(), ptr::null());
                ensure!(!thread_loop.is_null(), "pw_thread_loop_new failed");
                let loop_ptr = (api.thread_loop_get_loop)(thread_loop);
                let context = (api.context_new)(loop_ptr, ptr::null_mut(), 0);
                if context.is_null() {
                    (api.thread_loop_destroy)(thread_loop);
                    bail!("pw_context_new failed");
                }
                let core = (api.context_connect)(context, ptr::null_mut(), 0);
                if core.is_null() {
                    (api.context_destroy)(context);
                    (api.thread_loop_destroy)(thread_loop);
                    bail!("cannot connect to PipeWire daemon");
                }

                let props = (api.properties_new)(ptr::null());
                set_prop(api, props, c"application.name", "iroh-view");
                set_prop(api, props, c"media.type", "Video");
                set_prop(api, props, c"media.category", "Source");
                set_prop(api, props, c"media.role", "Camera");
                set_prop(api, props, c"media.class", "Video/Source");
                set_prop(api, props, c"node.name", &node_name);
                set_prop(api, props, c"node.description", &description);
                set_prop(api, props, c"node.driver", "true");
                set_prop(api, props, c"node.virtual", "true");

                let c_name = CString::new(description.as_str()).unwrap();
                let stream = (api.stream_new)(core, c_name.as_ptr(), props);
                if stream.is_null() {
                    (api.core_disconnect)(core);
                    (api.context_destroy)(context);
                    (api.thread_loop_destroy)(thread_loop);
                    bail!("pw_stream_new(virtual webcam) failed");
                }

                let mut init_black = Vec::new();
                fill_black_frame(RawPixelFormat::I420, width, height, &mut init_black);
                let inner = Box::into_raw(Box::new(PwVirtualInner {
                    api,
                    stream,
                    width,
                    height,
                    state: AtomicI32::new(PW_STREAM_STATE_UNCONNECTED),
                    streaming: AtomicBool::new(false),
                    delivered_frames: AtomicU64::new(0),
                    negotiated_format: Mutex::new(RawPixelFormat::I420),
                    frame_buf: Mutex::new(PwVirtualFrameBuf {
                        format: RawPixelFormat::I420,
                        data: init_black,
                        has_frame: false,
                    }),
                    error: Mutex::new(None),
                }));
                let mut hook = Box::new(std::mem::zeroed::<SpaHook>());
                let events = Box::new(PwStreamEvents {
                    version: PW_VERSION_STREAM_EVENTS,
                    _pad: 0,
                    destroy: None,
                    state_changed: Some(vcam_on_state_changed),
                    control_info: None,
                    io_changed: None,
                    param_changed: Some(vcam_on_param_changed),
                    add_buffer: None,
                    remove_buffer: None,
                    process: Some(vcam_on_process),
                    drained: None,
                    command: None,
                    trigger_done: None,
                });
                (api.stream_add_listener)(stream, hook.as_mut(), events.as_ref(), inner.cast());

                let mut fmt_pod = PodBuf::new();
                let obj = fmt_pod.begin_object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT);
                fmt_pod.prop_id(SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
                fmt_pod.prop_id(SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
                fmt_pod.prop_enum_ids(
                    SPA_FORMAT_VIDEO_FORMAT,
                    &[
                        SPA_VIDEO_FORMAT_I420,
                        SPA_VIDEO_FORMAT_I420,
                        SPA_VIDEO_FORMAT_NV12,
                        SPA_VIDEO_FORMAT_YUY2,
                        SPA_VIDEO_FORMAT_BGRX,
                        SPA_VIDEO_FORMAT_RGBX,
                        SPA_VIDEO_FORMAT_BGRA,
                        SPA_VIDEO_FORMAT_RGBA,
                    ],
                );
                fmt_pod.prop_rect(SPA_FORMAT_VIDEO_SIZE, width, height);
                fmt_pod.prop_range_frac(
                    SPA_FORMAT_VIDEO_FRAMERATE,
                    (fps, 1),
                    (0, 1),
                    (MAX_WEBCAM_FPS, 1),
                );
                fmt_pod.end_object(obj);

                let mut params = [fmt_pod.as_ptr()];
                let rc = (api.stream_connect)(
                    stream,
                    PW_DIRECTION_OUTPUT,
                    PW_ID_ANY,
                    PW_STREAM_FLAG_DRIVER | PW_STREAM_FLAG_MAP_BUFFERS,
                    params.as_mut_ptr(),
                    1,
                );
                let vcam = Self {
                    api,
                    thread_loop,
                    context,
                    core,
                    stream,
                    _hook: hook,
                    _events: events,
                    inner,
                    node_name,
                    description,
                };
                if rc < 0 {
                    bail!("pw_stream_connect(virtual webcam) failed ({rc})");
                }
                ensure!(
                    (api.thread_loop_start)(thread_loop) == 0,
                    "pw_thread_loop_start(virtual webcam) failed"
                );
                // Wait for PipeWire to register the node ID so it is discoverable immediately.
                let st = &*vcam.inner;
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut registered_id = PW_ID_ANY;
                while Instant::now() < deadline {
                    if let Some(err) = st.error.lock().unwrap().clone() {
                        bail!("{err}");
                    }
                    (api.thread_loop_lock)(thread_loop);
                    registered_id = (api.stream_get_node_id)(stream);
                    (api.thread_loop_unlock)(thread_loop);
                    if registered_id != PW_ID_ANY {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if registered_id == PW_ID_ANY {
                    let state = pw_stream_state_name(st.state.load(Ordering::Acquire));
                    bail!(
                        "timed out waiting for PipeWire virtual webcam '{}' to register node ID (state={state})",
                        vcam.node_name
                    );
                }
                Ok(vcam)
            }
        }

        fn current_format(&self) -> RawPixelFormat {
            let st = unsafe { &*self.inner };
            *st.negotiated_format.lock().unwrap()
        }

        fn publish_frame(&mut self, fmt: RawPixelFormat, bytes: &[u8]) {
            let st = unsafe { &*self.inner };
            {
                let mut guard = st.frame_buf.lock().unwrap();
                guard.format = fmt;
                guard.data.clear();
                guard.data.extend_from_slice(bytes);
                guard.has_frame = true;
            }
            // Synchronize under PipeWire's thread_loop_lock so the check against `streaming`
            // cannot race with `vcam_on_state_changed(STREAMING)` reading `frame_buf.has_frame`.
            unsafe {
                (self.api.thread_loop_lock)(self.thread_loop);
                if st.streaming.load(Ordering::Acquire) && (self.api.stream_is_driving)(self.stream)
                {
                    let _ = (self.api.stream_trigger_process)(self.stream);
                }
                (self.api.thread_loop_unlock)(self.thread_loop);
            }
        }
    }

    impl Drop for PipeWireVirtualWebcam {
        fn drop(&mut self) {
            unsafe {
                (self.api.thread_loop_stop)(self.thread_loop);
                (self.api.stream_destroy)(self.stream);
                (self.api.core_disconnect)(self.core);
                (self.api.context_destroy)(self.context);
                (self.api.thread_loop_destroy)(self.thread_loop);
                drop(Box::from_raw(self.inner));
            }
        }
    }

    // ---- Public Unix WebcamCapture & VirtualWebcam facades ----

    enum CaptureBackend {
        V4l2(V4l2Capture),
        PipeWire(PipeWireWebcamCapture),
    }

    /// Opt-in viewer-side webcam capture + H.264 encoder.
    /// Dropping immediately closes the underlying camera hardware / PipeWire stream.
    pub struct WebcamCapture {
        backend: CaptureBackend,
        encoder: WebcamEncoder,
        description: String,
    }

    impl WebcamCapture {
        pub fn new() -> Result<Self> {
            let (req_w, req_h, req_fps) = desired_webcam_params_from_env();
            let requested = std::env::var("IROH_VIEW_WEBCAM_SOURCE")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());

            let (backend, width, height, fps, description) = if let Some(src) = requested {
                if let Some(pw_target) = src.strip_prefix("pipewire:") {
                    let cap = PipeWireWebcamCapture::open(Some(pw_target), req_w, req_h, req_fps)?;
                    let (w, h, f, d) = (cap.width, cap.height, cap.fps, cap.description.clone());
                    (CaptureBackend::PipeWire(cap), w, h, f, d)
                } else if src.eq_ignore_ascii_case("pipewire") {
                    let cap = PipeWireWebcamCapture::open(None, req_w, req_h, req_fps)?;
                    let (w, h, f, d) = (cap.width, cap.height, cap.fps, cap.description.clone());
                    (CaptureBackend::PipeWire(cap), w, h, f, d)
                } else if src.starts_with('/') {
                    let cap = V4l2Capture::open(Path::new(&src), req_w, req_h, req_fps)?;
                    let (w, h, f, d) = (cap.width, cap.height, cap.fps, cap.description.clone());
                    (CaptureBackend::V4l2(cap), w, h, f, d)
                } else {
                    // Treat bare names as PipeWire target names.
                    let cap = PipeWireWebcamCapture::open(Some(&src), req_w, req_h, req_fps)?;
                    let (w, h, f, d) = (cap.width, cap.height, cap.fps, cap.description.clone());
                    (CaptureBackend::PipeWire(cap), w, h, f, d)
                }
            } else {
                // Auto-discovery: physical V4L2 camera first (skipping loopback/metadata nodes),
                // then non-IrohView PipeWire Video/Source node.
                let mut v4l2_found = None;
                for path in list_v4l2_device_paths() {
                    let Ok(fd) = open_v4l2_fd(&path, true) else {
                        continue;
                    };
                    let Ok((driver, _, caps)) = v4l2_query_cap(fd.as_raw_fd()) else {
                        continue;
                    };
                    drop(fd);
                    if (caps & V4L2_CAP_VIDEO_CAPTURE) == 0
                        || (caps & V4L2_CAP_STREAMING) == 0
                        || driver.to_ascii_lowercase().contains("loopback")
                    {
                        continue;
                    }
                    if let Ok(cap) = V4l2Capture::open(&path, req_w, req_h, req_fps) {
                        v4l2_found = Some(cap);
                        break;
                    }
                }
                if let Some(cap) = v4l2_found {
                    let (w, h, f, d) = (cap.width, cap.height, cap.fps, cap.description.clone());
                    (CaptureBackend::V4l2(cap), w, h, f, d)
                } else if let Ok(cap) = PipeWireWebcamCapture::open(None, req_w, req_h, req_fps) {
                    let (w, h, f, d) = (cap.width, cap.height, cap.fps, cap.description.clone());
                    (CaptureBackend::PipeWire(cap), w, h, f, d)
                } else {
                    bail!(
                        "no webcam found (checked V4L2 /dev/video* and PipeWire Video/Source; \
                         set IROH_VIEW_WEBCAM_SOURCE to select a device)"
                    );
                }
            };

            let encoder = WebcamEncoder::new(width, height, fps)?;
            Ok(Self {
                backend,
                encoder,
                description,
            })
        }

        pub fn width(&self) -> u32 {
            self.encoder.width()
        }

        pub fn height(&self) -> u32 {
            self.encoder.height()
        }

        pub fn fps(&self) -> u32 {
            self.encoder.fps()
        }

        pub fn description(&self) -> &str {
            &self.description
        }

        /// Poll for the next webcam frame (bounded wait so caller can exit immediately on stop)
        /// and encode it to H.264.
        pub fn next_encoded(&mut self, force_keyframe: bool) -> Result<Option<MediaFrame>> {
            let raw = match &mut self.backend {
                CaptureBackend::V4l2(v) => v.next_frame(50)?,
                CaptureBackend::PipeWire(p) => p.next_frame(Duration::from_millis(50))?,
            };
            let Some(raw) = raw else {
                return Ok(None);
            };
            self.encoder.encode_raw(&raw, force_keyframe)
        }
    }

    enum VirtualBackend {
        PipeWire(PipeWireVirtualWebcam),
        V4l2Loopback(V4l2LoopbackOutput),
    }

    /// Host-side virtual webcam receiving decoded H.264 frames from an opted-in viewer.
    /// Dropping immediately tears down the virtual PipeWire node or closes the v4l2loopback fd.
    pub struct VirtualWebcam {
        backend: VirtualBackend,
        decoder: WebcamDecoder,
        scratch: Vec<u8>,
        width: u32,
        height: u32,
        device_name: String,
        description: String,
    }

    impl VirtualWebcam {
        pub fn new(width: u32, height: u32, fps: u32) -> Result<Self> {
            let (width, height, fps) = normalize_webcam_params(width, height, fps);
            let requested = std::env::var("IROH_VIEW_VIRTUAL_WEBCAM_DEVICE")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());

            let (backend, device_name, description) = if let Some(dev) = requested {
                if dev.eq_ignore_ascii_case("pipewire") {
                    let pw_cam = PipeWireVirtualWebcam::new(width, height, fps)?;
                    let name = pw_cam.node_name.clone();
                    let desc = pw_cam.description.clone();
                    (VirtualBackend::PipeWire(pw_cam), name, desc)
                } else if dev.eq_ignore_ascii_case("v4l2") {
                    let path = find_v4l2loopback_device(false).context(
                        "no v4l2loopback video output device found (load v4l2loopback kernel module)",
                    )?;
                    let v4l = V4l2LoopbackOutput::open(&path, width, height)?;
                    let name = v4l.device_path.clone();
                    let desc = v4l.description.clone();
                    (VirtualBackend::V4l2Loopback(v4l), name, desc)
                } else {
                    let v4l = V4l2LoopbackOutput::open(Path::new(&dev), width, height)?;
                    let name = v4l.device_path.clone();
                    let desc = v4l.description.clone();
                    (VirtualBackend::V4l2Loopback(v4l), name, desc)
                }
            } else if let Some(iroh_v4l) = find_v4l2loopback_device(true)
                && let Ok(v4l) = V4l2LoopbackOutput::open(&iroh_v4l, width, height)
            {
                let name = v4l.device_path.clone();
                let desc = v4l.description.clone();
                (VirtualBackend::V4l2Loopback(v4l), name, desc)
            } else {
                match PipeWireVirtualWebcam::new(width, height, fps) {
                    Ok(pw_cam) => {
                        let name = pw_cam.node_name.clone();
                        let desc = pw_cam.description.clone();
                        (VirtualBackend::PipeWire(pw_cam), name, desc)
                    }
                    Err(pw_err) => {
                        if let Some(v4l_path) = find_v4l2loopback_device(false) {
                            let v4l = V4l2LoopbackOutput::open(&v4l_path, width, height)?;
                            let name = v4l.device_path.clone();
                            let desc = v4l.description.clone();
                            (VirtualBackend::V4l2Loopback(v4l), name, desc)
                        } else {
                            bail!(
                                "virtual webcam requires PipeWire ({pw_err:#}) or a v4l2loopback \
                                 device (set IROH_VIEW_VIRTUAL_WEBCAM_DEVICE=/dev/videoN)"
                            );
                        }
                    }
                }
            };

            let decoder = WebcamDecoder::new()?;
            Ok(Self {
                backend,
                decoder,
                scratch: Vec::new(),
                width,
                height,
                device_name,
                description,
            })
        }

        pub fn device_name(&self) -> &str {
            &self.device_name
        }

        pub fn description(&self) -> &str {
            &self.description
        }

        pub fn push(&mut self, frame: &MediaFrame) -> Result<()> {
            let target_fmt = match &self.backend {
                VirtualBackend::PipeWire(p) => p.current_format(),
                VirtualBackend::V4l2Loopback(v) => v.format,
            };
            let decoded = self.decoder.decode_into(
                &frame.data,
                target_fmt,
                self.width,
                self.height,
                &mut self.scratch,
            )?;
            if !decoded {
                return Ok(());
            }
            match &mut self.backend {
                VirtualBackend::PipeWire(p) => p.publish_frame(target_fmt, &self.scratch),
                VirtualBackend::V4l2Loopback(v) => v.write_frame(&self.scratch)?,
            }
            Ok(())
        }
    }

    #[cfg(test)]
    pub(super) fn test_pipewire_available() -> bool {
        pw().is_ok() && list_pipewire_video_sources().is_ok()
    }

    #[cfg(test)]
    pub(super) fn test_list_pipewire_video_nodes() -> Result<Vec<PipeWireVideoNode>> {
        list_pipewire_video_sources()
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(super) fn test_pipewire_capture_open(
        target: &str,
        w: u32,
        h: u32,
        fps: u32,
    ) -> Result<WebcamCapture> {
        let cap = PipeWireWebcamCapture::open(Some(target), w, h, fps)?;
        let (cw, ch, cf, desc) = (cap.width, cap.height, cap.fps, cap.description.clone());
        let encoder = WebcamEncoder::new(cw, ch, cf)?;
        Ok(WebcamCapture {
            backend: CaptureBackend::PipeWire(cap),
            encoder,
            description: desc,
        })
    }

    #[cfg(test)]
    pub(super) fn test_pipewire_virtual_new(w: u32, h: u32, fps: u32) -> Result<VirtualWebcam> {
        let pw_cam = PipeWireVirtualWebcam::new(w, h, fps)?;
        let device_name = pw_cam.node_name.clone();
        let description = pw_cam.description.clone();
        let decoder = WebcamDecoder::new()?;
        Ok(VirtualWebcam {
            backend: VirtualBackend::PipeWire(pw_cam),
            decoder,
            scratch: Vec::new(),
            width: w,
            height: h,
            device_name,
            description,
        })
    }

    #[cfg(test)]
    pub(super) fn test_pipewire_read_raw_frame_until<F>(
        target: &str,
        w: u32,
        h: u32,
        fps: u32,
        timeout: Duration,
        mut accept: F,
    ) -> Result<RawWebcamFrame>
    where
        F: FnMut(&RawWebcamFrame) -> bool,
    {
        let mut cap = PipeWireWebcamCapture::open(Some(target), w, h, fps)?;
        let deadline = Instant::now() + timeout;
        let mut seen = 0u64;
        while Instant::now() < deadline {
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50));
            if let Some(f) = cap.next_frame(wait)? {
                seen += 1;
                if accept(&f) {
                    return Ok(f);
                }
            }
        }
        let state = pw_stream_state_name(unsafe { (*cap.inner).state.load(Ordering::Acquire) });
        bail!(
            "timed out reading matching raw frame from PipeWire Video/Source '{target}' \
             (state={state}, frames_seen={seen})"
        )
    }
}

#[cfg(unix)]
pub use unix_impl::{VirtualWebcam, WebcamCapture};

// ============================================================================
// Windows backend (clean placeholder keeping Windows builds green until tested
// on live Windows hardware with Media Foundation / virtual camera driver)
// ============================================================================

#[cfg(windows)]
mod windows_impl {
    use super::*;

    pub struct WebcamCapture {
        width: u32,
        height: u32,
        fps: u32,
        description: String,
    }

    impl WebcamCapture {
        pub fn new() -> Result<Self> {
            bail!("viewer webcam capture is not yet implemented on Windows")
        }
        pub fn width(&self) -> u32 {
            self.width
        }
        pub fn height(&self) -> u32 {
            self.height
        }
        pub fn fps(&self) -> u32 {
            self.fps
        }
        pub fn description(&self) -> &str {
            &self.description
        }
        pub fn next_encoded(&mut self, _force_keyframe: bool) -> Result<Option<MediaFrame>> {
            bail!("viewer webcam capture is not yet implemented on Windows")
        }
    }

    pub struct VirtualWebcam {
        device_name: String,
        description: String,
    }

    impl VirtualWebcam {
        pub fn new(_width: u32, _height: u32, _fps: u32) -> Result<Self> {
            bail!(
                "host virtual webcam on Windows requires a virtual camera driver and is not yet implemented"
            )
        }
        pub fn device_name(&self) -> &str {
            &self.device_name
        }
        pub fn description(&self) -> &str {
            &self.description
        }
        pub fn push(&mut self, _frame: &MediaFrame) -> Result<()> {
            Ok(())
        }
    }
}

#[cfg(windows)]
pub use windows_impl::{VirtualWebcam, WebcamCapture};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webcam_send_gate_defaults_off_and_toggles_cleanly() {
        let gate = WebcamSendGate::new();
        assert!(!gate.is_enabled(), "viewer webcam gate must default to OFF");
        gate.set_enabled(true);
        assert!(gate.is_enabled());
        gate.set_enabled(false);
        assert!(!gate.is_enabled());
    }

    #[test]
    fn webcam_recovery_gate_state_machine_enforces_keyframes_and_cooldown() {
        let t0 = Instant::now();
        let mut gate = WebcamRecoveryGate::new(Duration::from_millis(500));
        assert!(gate.is_waiting_for_keyframe());

        // Delta frame before first keyframe is dropped and requests a keyframe once.
        assert_eq!(
            gate.observe_frame(1, false, t0),
            RecoveryDecision {
                decode: false,
                request_keyframe: true,
            }
        );
        // Second delta within cooldown is dropped without spamming another keyframe request.
        assert_eq!(
            gate.observe_frame(2, false, t0 + Duration::from_millis(100)),
            RecoveryDecision {
                decode: false,
                request_keyframe: false,
            }
        );
        // After cooldown, another delta re-requests a keyframe.
        assert_eq!(
            gate.observe_frame(3, false, t0 + Duration::from_millis(600)),
            RecoveryDecision {
                decode: false,
                request_keyframe: true,
            }
        );
        // Keyframe clears wait state and decodes.
        assert_eq!(
            gate.observe_frame(4, true, t0 + Duration::from_millis(650)),
            RecoveryDecision {
                decode: true,
                request_keyframe: false,
            }
        );
        assert!(!gate.is_waiting_for_keyframe());
        // Contiguous delta decodes.
        assert_eq!(
            gate.observe_frame(5, false, t0 + Duration::from_millis(680)),
            RecoveryDecision {
                decode: true,
                request_keyframe: false,
            }
        );
        // Duplicate / stale frame is silently ignored without triggering recovery.
        assert_eq!(
            gate.observe_frame(5, false, t0 + Duration::from_millis(690)),
            RecoveryDecision {
                decode: false,
                request_keyframe: false,
            }
        );
        assert!(!gate.is_waiting_for_keyframe());
        // Sequence gap (5 -> 7) enters recovery and requests keyframe once cooldown has elapsed.
        assert_eq!(
            gate.observe_frame(7, false, t0 + Duration::from_millis(1200)),
            RecoveryDecision {
                decode: false,
                request_keyframe: true,
            }
        );
        assert!(gate.is_waiting_for_keyframe());
        // Packet loss within cooldown keeps waiting without spamming.
        assert!(!gate.on_packet_loss(t0 + Duration::from_millis(1300)));
        // Keyframe recovers cleanly.
        assert_eq!(
            gate.observe_frame(8, true, t0 + Duration::from_millis(1350)),
            RecoveryDecision {
                decode: true,
                request_keyframe: false,
            }
        );
    }

    #[test]
    fn normalize_and_parse_webcam_params() {
        assert_eq!(normalize_webcam_params(0, 0, 0), (1280, 720, 30));
        assert_eq!(normalize_webcam_params(641, 481, 120), (640, 480, 60));
        assert_eq!(normalize_webcam_params(50, 50, 1), (160, 160, 5));
        assert_eq!(parse_webcam_size_str("640x480"), Some((640, 480)));
        assert_eq!(parse_webcam_size_str("1920X1080"), Some((1920, 1080)));
        assert_eq!(parse_webcam_size_str("bogus"), None);
    }

    #[test]
    fn h264_webcam_encoder_decoder_roundtrip_across_pixel_formats() {
        ff::init().unwrap();
        let w = 320u32;
        let h = 240u32;
        let mut enc = WebcamEncoder::new(w, h, 30).unwrap();
        let mut dec = WebcamDecoder::new().unwrap();

        // Build a bright green BGRx frame (B=20, G=220, R=30, X=255) and encode + decode to I420 and RGB24.
        let mut bgrx = vec![0u8; (w * h * 4) as usize];
        for px in bgrx.chunks_exact_mut(4) {
            px[0] = 20;
            px[1] = 220;
            px[2] = 30;
            px[3] = 255;
        }
        let raw = RawWebcamFrame::Pixels {
            format: RawPixelFormat::Bgrx,
            width: w,
            height: h,
            stride: (w * 4) as usize,
            data: bgrx,
        };
        let pkt = enc.encode_raw(&raw, true).unwrap().expect("expected H.264 keyframe");
        assert!(pkt.key, "first encoded webcam frame must be a keyframe");
        assert!(pkt.channel.is_webcam());

        let mut rgb_out = Vec::new();
        assert!(dec.decode_into(&pkt.data, RawPixelFormat::Rgb24, w, h, &mut rgb_out).unwrap());
        assert_eq!(rgb_out.len(), (w * h * 3) as usize);
        let center = ((h / 2) * w + (w / 2)) as usize * 3;
        let (r, g, b) = (rgb_out[center], rgb_out[center + 1], rgb_out[center + 2]);
        assert!(
            g > 180 && r < 80 && b < 80,
            "expected green pixel after H.264 roundtrip, got rgb=({r},{g},{b})"
        );

        // Second frame forced keyframe produces another IDR keyframe with contiguous sequence.
        let pkt2 = enc.encode_raw(&raw, true).unwrap().expect("expected forced keyframe");
        assert!(pkt2.key);
        assert_eq!(pkt2.sequence, pkt.sequence + 1);
    }

    #[cfg(unix)]
    #[test]
    fn live_pipewire_virtual_webcam_lifecycle_and_frame_delivery() {
        use std::sync::Arc;

        ff::init().unwrap();
        if !unix_impl::test_pipewire_available() {
            eprintln!("PipeWire unavailable; skipping live PipeWire virtual webcam test");
            return;
        }

        // Repeated create/use/teardown cycles verify zero leaked PipeWire nodes (Guardrail 1).
        for cycle in 0..2 {
            let mut vcam = unix_impl::test_pipewire_virtual_new(320, 240, 30).unwrap();
            let node_name = vcam.device_name().to_owned();
            let during = unix_impl::test_list_pipewire_video_nodes().unwrap();
            assert!(
                during.iter().any(|n| n.name == node_name),
                "cycle {cycle}: expected PipeWire node {node_name} to appear in registry"
            );

            // Build an encoded bright-blue frame and seed it BEFORE spawning the consumer so the
            // virtual webcam already has decoded blue pixels ready on its very first frame.
            let mut enc = WebcamEncoder::new(320, 240, 30).unwrap();
            let mut bgrx = vec![0u8; 320 * 240 * 4];
            for px in bgrx.chunks_exact_mut(4) {
                px[0] = 230; // B
                px[1] = 40; // G
                px[2] = 30; // R
                px[3] = 255;
            }
            let raw = RawWebcamFrame::Pixels {
                format: RawPixelFormat::Bgrx,
                width: 320,
                height: 240,
                stride: 320 * 4,
                data: bgrx,
            };
            let pkt = enc.encode_raw(&raw, true).unwrap().unwrap();
            vcam.push(&pkt).unwrap();

            let reader_done = Arc::new(AtomicBool::new(false));
            let reader_done_for_thread = Arc::clone(&reader_done);
            let node_for_reader = node_name.clone();
            let is_expected_blue = |frame: &RawWebcamFrame| -> bool {
                match frame {
                    RawWebcamFrame::Pixels {
                        format,
                        width,
                        height,
                        data,
                        ..
                    } => {
                        if (*width, *height) != (320, 240)
                            || data.len() < format.frame_bytes(*width, *height)
                        {
                            return false;
                        }
                        if *format == RawPixelFormat::I420 {
                            let y_len = (*width * *height) as usize;
                            let u_len = y_len / 4;
                            let u_mid = data[y_len + u_len / 2];
                            let v_mid = data[y_len + u_len + u_len / 2];
                            u_mid > 170 && v_mid < 120
                        } else {
                            true
                        }
                    }
                    RawWebcamFrame::Mjpeg(_) => false,
                }
            };
            let reader = std::thread::spawn(move || {
                struct DoneGuard(Arc<AtomicBool>);
                impl Drop for DoneGuard {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::Release);
                    }
                }
                let _done = DoneGuard(reader_done_for_thread);
                unix_impl::test_pipewire_read_raw_frame_until(
                    &node_for_reader,
                    320,
                    240,
                    30,
                    Duration::from_secs(10),
                    is_expected_blue,
                )
            });

            // Keep driving frames until the async PipeWire consumer finishes (instead of a fixed
            // iteration count that could stop pushing before WirePlumber finishes linking under load).
            let push_deadline = Instant::now() + Duration::from_secs(12);
            while !reader_done.load(Ordering::Acquire) && Instant::now() < push_deadline {
                vcam.push(&pkt).unwrap();
                std::thread::sleep(Duration::from_millis(25));
            }
            let received = reader
                .join()
                .unwrap()
                .expect("PipeWire consumer should receive decoded blue frame");
            match received {
                RawWebcamFrame::Pixels {
                    format,
                    width,
                    height,
                    data,
                    ..
                } => {
                    assert_eq!((width, height), (320, 240));
                    assert!(
                        data.len() >= format.frame_bytes(width, height),
                        "frame buffer too small for {format:?}"
                    );
                    if format == RawPixelFormat::I420 {
                        let y_len = (width * height) as usize;
                        let u_len = y_len / 4;
                        let u_mid = data[y_len + u_len / 2];
                        let v_mid = data[y_len + u_len + u_len / 2];
                        assert!(
                            u_mid > 170 && v_mid < 120,
                            "cycle {cycle}: expected decoded blue chroma from PipeWire virtual webcam, got U={u_mid} V={v_mid}"
                        );
                    }
                }
                RawWebcamFrame::Mjpeg(_) => panic!("unexpected MJPEG from PipeWire"),
            }

            // Scope leak check strictly to this cycle's node_name and poll with a bounded deadline
            // so PipeWire registry teardown latency under load never causes false leak failures.
            drop(vcam);
            let teardown_deadline = Instant::now() + Duration::from_secs(5);
            let mut still_present = true;
            while Instant::now() < teardown_deadline {
                let nodes = unix_impl::test_list_pipewire_video_nodes().unwrap();
                if !nodes.iter().any(|n| n.name == node_name) {
                    still_present = false;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(
                !still_present,
                "cycle {cycle}: virtual webcam PipeWire node {node_name} leaked after Drop"
            );
        }
    }
}
