use anyhow::{Context, Result, bail, ensure};
use ff::{
    codec, encoder,
    format::Pixel,
    frame,
    software::scaling::{context::Context as Scaler, flag::Flags},
};
use ffmpeg_next as ff;
use std::ptr;

fn av_result(code: i32) -> Result<()> {
    if code < 0 {
        bail!(ff::Error::from(code));
    }
    Ok(())
}

pub struct Encoder {
    pub name: String,
    encoder: encoder::Video,
    scaler: Option<Scaler>,
    sequence: i64,
    pub color_convert: crate::metrics::Samples,
    pub hw_upload: crate::metrics::Samples,
    pub submit: crate::metrics::Samples,
    pub receive: crate::metrics::Samples,
}

impl Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32, choice: &str) -> Result<Self> {
        let candidates: &[&str] = if choice == "auto" {
            &["h264_vaapi", "h264_nvenc", "libx264"]
        } else {
            &[choice]
        };
        let mut errors = Vec::new();
        for name in candidates {
            match Self::open(width, height, fps, bitrate, name) {
                Ok(encoder) => return Ok(encoder),
                Err(e) => errors.push(format!("{name}: {e:#}")),
            }
        }
        bail!("no usable encoder: {}", errors.join("; "))
    }
    fn open(width: u32, height: u32, fps: u32, bitrate: u32, name: &str) -> Result<Self> {
        let width = width & !1;
        let height = height & !1;
        let codec = encoder::find_by_name(name).context("encoder not installed")?;
        let mut encoder = codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()?;
        encoder.set_width(width);
        encoder.set_height(height);
        encoder.set_time_base((1, fps as i32));
        encoder.set_frame_rate(Some((fps as i32, 1)));
        encoder.set_bit_rate(bitrate as usize * 1000);
        encoder.set_max_b_frames(0);
        encoder.set_gop(fps);
        let pixel = match name {
            "h264_vaapi" => Pixel::NV12,
            "h264_nvenc" => Pixel::BGRA,
            _ => Pixel::YUV420P,
        };
        encoder.set_format(if name == "h264_vaapi" {
            Pixel::VAAPI
        } else {
            pixel
        });
        let mut options = ff::Dictionary::new();
        match name {
            "libx264" => {
                options.set("preset", "ultrafast");
                options.set("tune", "zerolatency");
                options.set(
                    "x264-params",
                    "repeat-headers=1:scenecut=0:sync-lookahead=0",
                );
            }
            "h264_nvenc" => {
                options.set("preset", "p1");
                options.set("tune", "ull");
                options.set("zerolatency", "1");
                options.set("rc-lookahead", "0");
                options.set("forced-idr", "1");
            }
            "h264_vaapi" => {
                options.set("async_depth", "1");
                options.set("rc_mode", "CBR");
            }
            _ => (),
        }
        unsafe {
            (*encoder.as_mut_ptr()).thread_count = 1;
            (*encoder.as_mut_ptr()).rc_buffer_size = (bitrate * 1000 / fps * 2) as i32;
            (*encoder.as_mut_ptr()).rc_max_rate = i64::from(bitrate) * 1000;
            if name == "h264_vaapi" {
                let mut device = ptr::null_mut();
                av_result(ff::ffi::av_hwdevice_ctx_create(
                    &mut device,
                    ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    ptr::null(),
                    ptr::null_mut(),
                    0,
                ))?;
                (*encoder.as_mut_ptr()).hw_device_ctx = device;
                let frames = ff::ffi::av_hwframe_ctx_alloc(device);
                ensure!(!frames.is_null(), "cannot allocate GPU frame pool");
                (*encoder.as_mut_ptr()).hw_frames_ctx = frames;
                let context = (*frames).data.cast::<ff::ffi::AVHWFramesContext>();
                (*context).format = Pixel::VAAPI.into();
                (*context).sw_format = Pixel::NV12.into();
                (*context).width = width as i32;
                (*context).height = height as i32;
                (*context).initial_pool_size = 4;
                av_result(ff::ffi::av_hwframe_ctx_init(frames))?;
            }
        }
        let encoder = encoder.open_with(options)?;
        let scaler = if pixel == Pixel::BGRA {
            None
        } else {
            Some(Scaler::get(
                Pixel::BGRA,
                width,
                height,
                pixel,
                width,
                height,
                Flags::FAST_BILINEAR,
            )?)
        };
        Ok(Self {
            name: name.into(),
            encoder,
            scaler,
            sequence: 0,
            color_convert: Default::default(),
            hw_upload: Default::default(),
            submit: Default::default(),
            receive: Default::default(),
        })
    }
    pub fn encode(
        &mut self,
        mut input: frame::Video,
        force_key: bool,
    ) -> Result<Vec<(bool, Vec<u8>)>> {
        if let Some(scaler) = &mut self.scaler {
            let start = std::time::Instant::now();
            let mut output = frame::Video::empty();
            scaler.run(&input, &mut output)?;
            input = output;
            self.color_convert.record(start.elapsed());
        }
        if self.name == "h264_vaapi" {
            let start = std::time::Instant::now();
            let mut gpu = frame::Video::empty();
            unsafe {
                av_result(ff::ffi::av_hwframe_get_buffer(
                    (*self.encoder.as_mut_ptr()).hw_frames_ctx,
                    gpu.as_mut_ptr(),
                    0,
                ))?;
                av_result(ff::ffi::av_hwframe_transfer_data(
                    gpu.as_mut_ptr(),
                    input.as_ptr(),
                    0,
                ))?;
            }
            input = gpu;
            self.hw_upload.record(start.elapsed());
        }
        input.set_pts(Some(self.sequence));
        self.sequence += 1;
        input.set_kind(if force_key {
            ff::picture::Type::I
        } else {
            ff::picture::Type::None
        });
        let start = std::time::Instant::now();
        self.encoder.send_frame(&input)?;
        self.submit.record(start.elapsed());
        let start = std::time::Instant::now();
        let mut out = Vec::new();
        let mut packet = ff::Packet::empty();
        loop {
            match self.encoder.receive_packet(&mut packet) {
                Ok(()) => out.push((packet.is_key(), packet.data().unwrap_or_default().to_vec())),
                Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => break,
                Err(e) => return Err(e.into()),
            }
        }
        self.receive.record(start.elapsed());
        Ok(out)
    }
}

unsafe extern "C" fn decode_format(
    _: *mut ff::ffi::AVCodecContext,
    formats: *const ff::ffi::AVPixelFormat,
) -> ff::ffi::AVPixelFormat {
    unsafe {
        let mut p = formats;
        while *p != ff::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p == ff::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI {
                return *p;
            }
            p = p.add(1);
        }
        // FFmpeg can fall back to its software format when hardware rejects a stream.
        p = formats;
        while *p != ff::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            let descriptor = ff::ffi::av_pix_fmt_desc_get(*p);
            if !descriptor.is_null()
                && (*descriptor).flags & ff::ffi::AV_PIX_FMT_FLAG_HWACCEL as u64 == 0
            {
                return *p;
            }
            p = p.add(1);
        }
        ff::ffi::AVPixelFormat::AV_PIX_FMT_NONE
    }
}

pub struct Decoder {
    pub name: String,
    decoder: ff::decoder::Video,
    scaler: Option<Scaler>,
    shape: (Pixel, u32, u32),
}

impl Decoder {
    pub fn new() -> Result<Self> {
        let codec = ff::decoder::find(codec::Id::H264).context("H264 decoder missing")?;
        let mut context = codec::context::Context::new_with_codec(codec);
        unsafe {
            (*context.as_mut_ptr()).thread_count = 1;
            (*context.as_mut_ptr()).flags |= ff::ffi::AV_CODEC_FLAG_LOW_DELAY as i32;
            let mut device = ptr::null_mut();
            if ff::ffi::av_hwdevice_ctx_create(
                &mut device,
                ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                ptr::null(),
                ptr::null_mut(),
                0,
            ) >= 0
            {
                (*context.as_mut_ptr()).hw_device_ctx = device;
                (*context.as_mut_ptr()).get_format = Some(decode_format);
            }
        }
        Ok(Self {
            name: "H264 software".into(),
            decoder: context.decoder().video()?,
            scaler: None,
            shape: (Pixel::None, 0, 0),
        })
    }
    pub fn decode(&mut self, bytes: &[u8]) -> Result<Option<frame::Video>> {
        self.decoder.send_packet(&ff::Packet::copy(bytes))?;
        let mut latest = None;
        loop {
            let mut frame = frame::Video::empty();
            match self.decoder.receive_frame(&mut frame) {
                Ok(()) => {
                    if frame.format() == Pixel::VAAPI {
                        self.name = "H264 VAAPI".into();
                    } else {
                        self.name = "H264 software".into();
                    }
                    ensure!(
                        u64::from(frame.width()) * u64::from(frame.height()) <= 33_177_600,
                        "decoded frame too large"
                    );
                    latest = Some(frame);
                }
                Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(latest)
    }
    pub fn rgba(&mut self, input: &frame::Video) -> Result<frame::Video> {
        let mut downloaded = frame::Video::empty();
        let input = if input.format() == Pixel::VAAPI {
            unsafe {
                av_result(ff::ffi::av_hwframe_transfer_data(
                    downloaded.as_mut_ptr(),
                    input.as_ptr(),
                    0,
                ))?;
            }
            &downloaded
        } else {
            input
        };
        let shape = (input.format(), input.width(), input.height());
        if self.shape != shape {
            self.scaler = Some(Scaler::get(
                shape.0,
                shape.1,
                shape.2,
                Pixel::RGBA,
                shape.1,
                shape.2,
                Flags::FAST_BILINEAR,
            )?);
            self.shape = shape;
        }
        let mut rgba = frame::Video::empty();
        self.scaler.as_mut().unwrap().run(input, &mut rgba)?;
        Ok(rgba)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn software_codec_round_trip_and_forced_keyframe() {
        ff::init().unwrap();
        let mut encoder = Encoder::new(128, 64, 60, 1000, "libx264").unwrap();
        let mut decoder = Decoder::new().unwrap();
        for i in 0..5 {
            let mut frame = frame::Video::new(Pixel::BGRA, 128, 64);
            for p in frame.data_mut(0).as_chunks_mut::<4>().0 {
                p.copy_from_slice(&[20, 100, 200, 255]);
            }
            let packets = encoder.encode(frame, i == 3).unwrap();
            assert_eq!(packets.len(), 1);
            if i == 0 || i == 3 {
                assert!(packets[0].0);
            }
            let decoded = decoder.decode(&packets[0].1).unwrap().unwrap();
            let decoded = decoder.rgba(&decoded).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (128, 64));
            assert!((decoded.data(0)[0] as i32 - 200).abs() < 10);
        }
    }
}
