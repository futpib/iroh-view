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

struct FramePool(*mut ff::ffi::AVBufferRef);

impl FramePool {
    unsafe fn new(
        device: *mut ff::ffi::AVBufferRef,
        width: u32,
        height: u32,
        format: Pixel,
    ) -> Result<Self> {
        unsafe {
            let pool = Self(ff::ffi::av_hwframe_ctx_alloc(device));
            ensure!(!pool.0.is_null(), "cannot allocate GPU frame pool");
            let context = (*pool.0).data.cast::<ff::ffi::AVHWFramesContext>();
            let kind = (*(*device).data.cast::<ff::ffi::AVHWDeviceContext>()).type_;
            (*context).format = if kind == ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA {
                Pixel::CUDA.into()
            } else {
                Pixel::VAAPI.into()
            };
            (*context).sw_format = format.into();
            (*context).width = width as i32;
            (*context).height = height as i32;
            (*context).initial_pool_size = 3;
            av_result(ff::ffi::av_hwframe_ctx_init(pool.0))?;
            Ok(pool)
        }
    }
    fn allocate(&self) -> Result<frame::Video> {
        let mut gpu = frame::Video::empty();
        unsafe {
            av_result(ff::ffi::av_hwframe_get_buffer(self.0, gpu.as_mut_ptr(), 0))?;
        }
        Ok(gpu)
    }
    fn upload(&self, input: &frame::Video) -> Result<frame::Video> {
        let mut gpu = self.allocate()?;
        unsafe {
            av_result(ff::ffi::av_hwframe_transfer_data(
                gpu.as_mut_ptr(),
                input.as_ptr(),
                0,
            ))?;
        }
        Ok(gpu)
    }
}

impl Drop for FramePool {
    fn drop(&mut self) {
        unsafe { ff::ffi::av_buffer_unref(&mut self.0) };
    }
}

struct VaapiConverter {
    graph: ff::filter::Graph,
    input: FramePool,
}

struct CudaConverter {
    capture: crate::capture_cuda::Capture,
    input: FramePool,
}

impl CudaConverter {
    unsafe fn new(device: *mut ff::ffi::AVBufferRef, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let input = FramePool::new(device, width, height, Pixel::RGBA)?;
            let capture = crate::capture_cuda::Capture::new(device, width, height)?;
            Ok(Self { capture, input })
        }
    }
}

impl VaapiConverter {
    unsafe fn new(
        device: *mut ff::ffi::AVBufferRef,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        let input = unsafe { FramePool::new(device, width, height, Pixel::BGRA)? };
        let mut graph = ff::filter::Graph::new();
        unsafe { (*graph.as_mut_ptr()).nb_threads = 1 };
        unsafe {
            let buffer = ff::filter::find("buffer").context("buffer filter missing")?;
            let source = ff::ffi::avfilter_graph_alloc_filter(
                graph.as_mut_ptr(),
                buffer.as_ptr(),
                c"in".as_ptr(),
            );
            ensure!(!source.is_null(), "cannot allocate buffer filter");
            let params = ff::ffi::av_buffersrc_parameters_alloc();
            ensure!(!params.is_null(), "cannot allocate filter parameters");
            (*params).format = ff::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI as i32;
            (*params).width = width as i32;
            (*params).height = height as i32;
            (*params).time_base = ff::Rational(1, fps as i32).into();
            (*params).sample_aspect_ratio = ff::Rational(1, 1).into();
            (*params).hw_frames_ctx = input.0;
            (*params).color_space = ff::ffi::AVColorSpace::AVCOL_SPC_RGB;
            (*params).color_range = ff::ffi::AVColorRange::AVCOL_RANGE_JPEG;
            let result = ff::ffi::av_buffersrc_parameters_set(source, params);
            // The filter takes its own reference; params only borrows the input pool.
            ff::ffi::av_free(params.cast());
            av_result(result)?;
            av_result(ff::ffi::avfilter_init_str(source, ptr::null()))?;
        }
        graph.add(
            &ff::filter::find("buffersink").context("buffersink filter missing")?,
            "out",
            "",
        )?;
        graph.output("in", 0)?.input("out", 0)?.parse(
            "scale_vaapi=format=nv12:mode=fast:out_color_matrix=smpte170m:out_range=limited",
        )?;
        graph.validate()?;
        Ok(Self { graph, input })
    }
    fn convert(&mut self, input: &frame::Video) -> Result<frame::Video> {
        self.graph.get("in").unwrap().source().add(input)?;
        let mut output = frame::Video::empty();
        self.graph.get("out").unwrap().sink().frame(&mut output)?;
        Ok(output)
    }
}

pub struct Encoder {
    pub name: String,
    pub qp: Option<u8>,
    pub low_power: bool,
    pub bitrate: u32,
    encoder: encoder::Video,
    scaler: Option<Scaler>,
    converter: Option<VaapiConverter>,
    cuda: Option<CudaConverter>,
    qsv_input: Option<FramePool>,
    capture_lease: Option<(i64, frame::Video)>,
    sequence: i64,
    pub color_convert: crate::metrics::Samples,
    pub hw_upload: crate::metrics::Samples,
    pub hw_import: crate::metrics::Samples,
    pub submit: crate::metrics::Samples,
    pub receive: crate::metrics::Samples,
}

impl Encoder {
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        choice: &str,
        qp: Option<u8>,
    ) -> Result<Self> {
        let candidates: &[&str] = if choice == "auto" {
            if crate::graphics::renderer_vendor()
                .is_ok_and(|vendor| vendor.to_lowercase().contains("nvidia"))
            {
                &["h264_nvenc", "h264_vaapi", "libx264"]
            } else {
                &["h264_vaapi", "h264_nvenc", "libx264"]
            }
        } else {
            &[choice]
        };
        eprintln!(
            "Encoder setup: {}x{} at {fps} fps requested; encoder={choice}",
            width & !1,
            height & !1
        );
        if choice == "auto" {
            eprintln!(
                "Encoder auto: checking hardware support, then libx264 (CPU). Failed probes below are recoverable if a later encoder succeeds."
            );
        }
        let mut errors = Vec::new();
        let mut attempt = |name: &str, low_power: bool| {
            let candidate = if name == "h264_vaapi" {
                format!("{name} low_power={low_power}")
            } else {
                name.to_owned()
            };
            eprintln!("Encoder probe: {candidate}");
            match Self::open(width, height, fps, bitrate, name, qp, low_power) {
                Ok(encoder) => {
                    let rate = qp.map_or_else(
                        || format!("target {bitrate} kbit/s"),
                        |qp| format!("QP {qp}, uncapped bitrate"),
                    );
                    eprintln!("Encoder ready: {candidate}; {rate}");
                    if name == "libx264" && !errors.is_empty() {
                        eprintln!(
                            "Encoder fallback: hardware encoding unavailable; continuing with libx264 on the CPU. Frame rate may be lower."
                        );
                    }
                    Some(encoder)
                }
                Err(e) => {
                    let error = format!("{candidate}: {e:#}");
                    eprintln!("Encoder probe unavailable: {error}");
                    errors.push(error);
                    None
                }
            }
        };
        for name in candidates {
            let modes: &[bool] = if *name == "h264_vaapi" {
                &[true, false]
            } else {
                &[false]
            };
            for &low_power in modes {
                if choice == "auto" && *name == "h264_vaapi" && !low_power && qp.is_none() {
                    // Software BRC can avoid the slower normal-engine VAAPI rate control.
                    if let Some(encoder) = attempt("h264_qsv", false) {
                        return Ok(encoder);
                    }
                }
                if let Some(encoder) = attempt(name, low_power) {
                    return Ok(encoder);
                }
            }
        }
        bail!("no usable encoder: {}", errors.join("; "))
    }
    fn open(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        name: &str,
        qp: Option<u8>,
        low_power: bool,
    ) -> Result<Self> {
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
        encoder.set_bit_rate(if qp.is_some() {
            0
        } else {
            bitrate as usize * 1000
        });
        encoder.set_max_b_frames(0);
        encoder.set_gop(fps);
        let mut pixel = match name {
            "h264_vaapi" | "h264_qsv" => Pixel::NV12,
            "h264_nvenc" => Pixel::BGRA,
            _ => Pixel::YUV420P,
        };
        encoder.set_format(match name {
            "h264_vaapi" => Pixel::VAAPI,
            "h264_qsv" => Pixel::QSV,
            _ => pixel,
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
                options.set("delay", "0");
                options.set("surfaces", "1");
                options.set("zerolatency", "1");
                options.set("rc-lookahead", "0");
                options.set("forced-idr", "1");
                options.set("rc", if qp.is_some() { "constqp" } else { "cbr" });
            }
            "h264_vaapi" => {
                options.set("async_depth", "1");
                options.set("rc_mode", if qp.is_some() { "CQP" } else { "CBR" });
                if low_power {
                    options.set("low_power", "1");
                }
            }
            "h264_qsv" => {
                options.set("preset", "veryfast");
                options.set("async_depth", "1");
                options.set("low_power", "0");
                options.set("extbrc", if qp.is_some() { "0" } else { "1" });
                options.set("look_ahead", "0");
                options.set("look_ahead_depth", "0");
                options.set("adaptive_i", "0");
                options.set("adaptive_b", "0");
                options.set("forced_idr", "1");
                options.set("repeat_pps", "1");
            }
            _ => (),
        }
        if let Some(qp) = qp
            && name != "h264_qsv"
        {
            options.set("qp", &qp.to_string());
        }
        let mut converter = None;
        let mut cuda = None;
        let mut qsv_input = None;
        unsafe {
            (*encoder.as_mut_ptr()).thread_count = 1;
            if name == "h264_qsv"
                && let Some(qp) = qp
            {
                (*encoder.as_mut_ptr()).flags |= ff::ffi::AV_CODEC_FLAG_QSCALE as i32;
                (*encoder.as_mut_ptr()).global_quality = i32::from(qp) * ff::ffi::FF_QP2LAMBDA;
            }
            if qp.is_none() {
                (*encoder.as_mut_ptr()).rc_buffer_size = (bitrate * 1000 / fps * 2) as i32;
                if name == "h264_qsv" {
                    // ExtBRC needs room for detailed keyframes; this does not queue frames.
                    (*encoder.as_mut_ptr()).rc_buffer_size = (*encoder.as_ptr())
                        .rc_buffer_size
                        .max((bitrate * 100) as i32);
                }
                (*encoder.as_mut_ptr()).rc_max_rate = i64::from(bitrate) * 1000;
            }
            if matches!(name, "h264_vaapi" | "h264_qsv") {
                let mut device = ptr::null_mut();
                av_result(ff::ffi::av_hwdevice_ctx_create(
                    &mut device,
                    ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    ptr::null(),
                    ptr::null_mut(),
                    0,
                ))?;
                (*encoder.as_mut_ptr()).hw_device_ctx = device;
                if std::env::var("IROH_VIEW_GPU_CONVERT").as_deref() != Ok("0") {
                    match VaapiConverter::new(device, width, height, fps) {
                        Ok(vpp) => converter = Some(vpp),
                        Err(e) => eprintln!("VAAPI color conversion unavailable: {e:#}"),
                    }
                }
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
                if name == "h264_qsv" {
                    let mut qsv_device = ptr::null_mut();
                    av_result(ff::ffi::av_hwdevice_ctx_create_derived(
                        &mut qsv_device,
                        ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_QSV,
                        device,
                        0,
                    ))?;
                    ff::ffi::av_buffer_unref(&mut (*encoder.as_mut_ptr()).hw_device_ctx);
                    (*encoder.as_mut_ptr()).hw_device_ctx = qsv_device;
                    let source = if let Some(converter) = &mut converter {
                        ff::ffi::av_buffersink_get_hw_frames_ctx(
                            converter.graph.get("out").unwrap().as_ptr(),
                        )
                    } else {
                        frames
                    };
                    ensure!(!source.is_null(), "QSV requires a VAAPI input pool");
                    let input = FramePool(ff::ffi::av_buffer_ref(source));
                    ensure!(!input.0.is_null(), "cannot reference QSV input pool");
                    let mut qsv_frames = ptr::null_mut();
                    av_result(ff::ffi::av_hwframe_ctx_create_derived(
                        &mut qsv_frames,
                        Pixel::QSV.into(),
                        qsv_device,
                        input.0,
                        ff::ffi::AV_HWFRAME_MAP_READ as i32,
                    ))?;
                    ff::ffi::av_buffer_unref(&mut (*encoder.as_mut_ptr()).hw_frames_ctx);
                    (*encoder.as_mut_ptr()).hw_frames_ctx = qsv_frames;
                    qsv_input = Some(input);
                }
            }
            if name == "h264_nvenc" && std::env::var("IROH_VIEW_GPU_CONVERT").as_deref() != Ok("0")
            {
                let mut device = ptr::null_mut();
                let initialized = ff::ffi::av_hwdevice_ctx_create(
                    &mut device,
                    ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
                    ptr::null(),
                    ptr::null_mut(),
                    0,
                );
                if initialized >= 0 {
                    match CudaConverter::new(device, width, height) {
                        Ok(capture) => {
                            (*encoder.as_mut_ptr()).hw_device_ctx = device;
                            (*encoder.as_mut_ptr()).hw_frames_ctx =
                                ff::ffi::av_buffer_ref(capture.input.0);
                            ensure!(
                                !(*encoder.as_ptr()).hw_frames_ctx.is_null(),
                                "cannot reference CUDA input pool"
                            );
                            pixel = Pixel::RGBA;
                            encoder.set_format(Pixel::CUDA);
                            cuda = Some(capture);
                        }
                        Err(e) => {
                            eprintln!("CUDA capture unavailable; using CPU frames: {e:#}");
                            ff::ffi::av_buffer_unref(&mut device);
                        }
                    }
                }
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
            qp,
            low_power,
            bitrate,
            encoder,
            scaler,
            converter,
            cuda,
            qsv_input,
            capture_lease: None,
            sequence: 0,
            color_convert: Default::default(),
            hw_upload: Default::default(),
            hw_import: Default::default(),
            submit: Default::default(),
            receive: Default::default(),
        })
    }
    pub fn encode(
        &mut self,
        mut input: frame::Video,
        force_key: bool,
    ) -> Result<Vec<(bool, Vec<u8>)>> {
        if !matches!(input.format(), Pixel::VAAPI | Pixel::QSV)
            && let Some(converter) = &mut self.converter
        {
            let converted = (|| -> Result<_> {
                let start = std::time::Instant::now();
                let mut gpu = converter.input.upload(&input)?;
                self.hw_upload.record(start.elapsed());
                gpu.set_pts(Some(self.sequence));
                gpu.set_color_space(ff::color::Space::RGB);
                gpu.set_color_range(ff::color::Range::JPEG);
                let start = std::time::Instant::now();
                let output = converter.convert(&gpu)?;
                self.color_convert.record(start.elapsed());
                Ok(output)
            })();
            match converted {
                Ok(output) => input = output,
                Err(e) => {
                    eprintln!("VAAPI color conversion failed; using CPU conversion: {e:#}");
                    self.converter = None;
                }
            }
        }
        if !matches!(input.format(), Pixel::VAAPI | Pixel::CUDA | Pixel::QSV)
            && let Some(scaler) = &mut self.scaler
        {
            let start = std::time::Instant::now();
            let mut output = frame::Video::empty();
            scaler.run(&input, &mut output)?;
            input = output;
            self.color_convert.record(start.elapsed());
        }
        if input.format() != Pixel::CUDA
            && let Some(cuda) = &self.cuda
        {
            let start = std::time::Instant::now();
            input = cuda.input.upload(&input)?;
            self.hw_upload.record(start.elapsed());
        }
        if self.name == "h264_vaapi" && input.format() != Pixel::VAAPI {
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
        if let Some(pool) = &self.qsv_input
            && input.format() != Pixel::QSV
        {
            if input.format() != Pixel::VAAPI {
                let start = std::time::Instant::now();
                input = pool.upload(&input)?;
                self.hw_upload.record(start.elapsed());
            }
            let start = std::time::Instant::now();
            let mut mapped = frame::Video::empty();
            mapped.set_format(Pixel::QSV);
            unsafe {
                (*mapped.as_mut_ptr()).hw_frames_ctx =
                    ff::ffi::av_buffer_ref((*self.encoder.as_ptr()).hw_frames_ctx);
                ensure!(
                    !(*mapped.as_ptr()).hw_frames_ctx.is_null(),
                    "cannot reference QSV frame pool"
                );
                // VAAPI rejects DIRECT before QSV can import the surface handle.
                av_result(ff::ffi::av_hwframe_map(
                    mapped.as_mut_ptr(),
                    input.as_ptr(),
                    ff::ffi::AV_HWFRAME_MAP_READ as i32,
                ))
                .context("map VAAPI surface into QSV")?;
                av_result(ff::ffi::av_frame_copy_props(
                    mapped.as_mut_ptr(),
                    input.as_ptr(),
                ))?;
            }
            input = mapped;
            self.hw_import.record(start.elapsed());
        }
        input.set_pts(Some(self.sequence));
        self.sequence += 1;
        input.set_kind(if force_key {
            ff::picture::Type::I
        } else {
            ff::picture::Type::None
        });
        let start = std::time::Instant::now();
        self.encoder
            .send_frame(&input)
            .context("submit video frame to encoder")?;
        self.submit.record(start.elapsed());
        let start = std::time::Instant::now();
        let mut out = Vec::new();
        let mut packet = ff::Packet::empty();
        loop {
            match self.encoder.receive_packet(&mut packet) {
                Ok(()) => {
                    out.push((packet.is_key(), packet.data().unwrap_or_default().to_vec()));
                    if self
                        .capture_lease
                        .as_ref()
                        .is_some_and(|(pts, _)| packet.pts() == Some(*pts))
                    {
                        // The completed packet proves the encoder and VPP finished reading it.
                        self.capture_lease = None;
                    }
                }
                Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => break,
                Err(e) => return Err(e.into()),
            }
        }
        self.receive.record(start.elapsed());
        Ok(out)
    }
    pub fn gpu_conversion(&self) -> bool {
        self.converter.is_some() || self.cuda.is_some()
    }
    pub fn prepare_capture(&mut self, input: &frame::Video) -> Result<frame::Video> {
        if let Some(cuda) = &mut self.cuda {
            let start = std::time::Instant::now();
            let mut output = cuda.input.allocate()?;
            cuda.capture.copy(input, &mut output)?;
            self.hw_import.record(start.elapsed());
            return Ok(output);
        }
        ensure!(
            self.capture_lease.is_none(),
            "previous GPU capture still in flight"
        );
        let converter = self
            .converter
            .as_mut()
            .context("GPU conversion unavailable")?;
        let start = std::time::Instant::now();
        let mut gpu = frame::Video::empty();
        gpu.set_format(Pixel::VAAPI);
        unsafe {
            (*gpu.as_mut_ptr()).hw_frames_ctx = ff::ffi::av_buffer_ref(converter.input.0);
            ensure!(
                !(*gpu.as_ptr()).hw_frames_ctx.is_null(),
                "cannot reference GPU input pool"
            );
            av_result(ff::ffi::av_hwframe_map(
                gpu.as_mut_ptr(),
                input.as_ptr(),
                ff::ffi::AV_HWFRAME_MAP_READ as i32 | ff::ffi::AV_HWFRAME_MAP_DIRECT as i32,
            ))?;
        }
        self.hw_import.record(start.elapsed());
        gpu.set_pts(Some(self.sequence));
        gpu.set_color_space(ff::color::Space::RGB);
        gpu.set_color_range(ff::color::Range::JPEG);
        let start = std::time::Instant::now();
        let converted = converter.convert(&gpu)?;
        self.color_convert.record(start.elapsed());
        self.capture_lease = Some((self.sequence, gpu));
        Ok(converted)
    }
}

unsafe extern "C" fn decode_format(
    context: *mut ff::ffi::AVCodecContext,
    formats: *const ff::ffi::AVPixelFormat,
) -> ff::ffi::AVPixelFormat {
    unsafe {
        let device = (*(*context).hw_device_ctx)
            .data
            .cast::<ff::ffi::AVHWDeviceContext>();
        let hardware = if (*device).type_ == ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA {
            ff::ffi::AVPixelFormat::AV_PIX_FMT_CUDA
        } else {
            ff::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI
        };
        let mut p = formats;
        while *p != ff::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p == hardware {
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
    pub fn new(renderer: &str) -> Result<Self> {
        let codec = ff::decoder::find(codec::Id::H264).context("H264 decoder missing")?;
        let mut context = codec::context::Context::new_with_codec(codec);
        unsafe {
            (*context.as_mut_ptr()).thread_count = 1;
            (*context.as_mut_ptr()).flags |= ff::ffi::AV_CODEC_FLAG_LOW_DELAY as i32;
            let vaapi = ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI;
            let cuda = ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA;
            let candidates = if renderer.to_lowercase().contains("nvidia") {
                [cuda, vaapi]
            } else {
                [vaapi, cuda]
            };
            for candidate in candidates {
                let mut device = ptr::null_mut();
                if ff::ffi::av_hwdevice_ctx_create(
                    &mut device,
                    candidate,
                    ptr::null(),
                    ptr::null_mut(),
                    0,
                ) >= 0
                {
                    (*context.as_mut_ptr()).hw_device_ctx = device;
                    (*context.as_mut_ptr()).get_format = Some(decode_format);
                    break;
                }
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
                    self.name = match frame.format() {
                        Pixel::VAAPI => "H264 VAAPI",
                        Pixel::CUDA => "H264 CUDA",
                        _ => "H264 software",
                    }
                    .into();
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
        let input = if matches!(input.format(), Pixel::VAAPI | Pixel::CUDA) {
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
    fn software_codec_modes_reconfigure_and_force_keyframes() {
        codec_modes_reconfigure_and_force_keyframes("libx264");
    }
    #[test]
    #[ignore = "requires NVIDIA NVENC and CUDA H264 decoding"]
    fn nvenc_emits_each_frame_without_delay() {
        codec_modes_reconfigure_and_force_keyframes("h264_nvenc");
    }
    #[test]
    #[ignore = "requires VAAPI H264 encoding and decoding"]
    fn vaapi_emits_each_frame_without_delay() {
        codec_modes_reconfigure_and_force_keyframes("h264_vaapi");
    }
    #[test]
    #[ignore = "requires Intel QSV runtime and VAAPI H264 encoding and decoding"]
    fn qsv_emits_each_frame_without_delay() {
        codec_modes_reconfigure_and_force_keyframes("h264_qsv");
    }
    #[test]
    #[ignore = "requires Intel QSV runtime and native 4K encoding"]
    fn qsv_detailed_4k_keyframes_keep_bitrate_control() {
        ff::init().unwrap();
        let mut encoder = Encoder::new(3840, 2160, 60, 12_000, "h264_qsv", None).unwrap();
        let mut frame = frame::Video::new(Pixel::BGRA, 3840, 2160);
        let stride = frame.stride(0);
        for (y, row) in frame.data_mut(0).chunks_mut(stride).enumerate() {
            for (x, pixel) in row[..3840 * 4]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .enumerate()
            {
                pixel.copy_from_slice(
                    if (3..=6).contains(&(y % 16)) && (8..=52).contains(&(x % 64)) {
                        &[210, 210, 210, 255]
                    } else {
                        &[80, 130, 25, 255]
                    },
                );
            }
        }
        let mut bytes = 0;
        for index in 0..60 {
            let packets = encoder.encode(frame.clone(), index == 30).unwrap();
            assert_eq!(
                packets.len(),
                1,
                "each input must produce its packet immediately"
            );
            assert!(!packets[0].1.is_empty());
            if index == 0 || index == 30 {
                assert!(packets[0].0, "detailed keyframe was not emitted");
            }
            bytes += packets[0].1.len();
        }
        assert!(
            bytes * 8 <= 12_000_000 + 2 * 1_200_000,
            "CBR budget exceeded: {bytes} bytes"
        );
    }
    fn codec_modes_reconfigure_and_force_keyframes(choice: &str) {
        ff::init().unwrap();
        if std::env::var_os("IROH_VIEW_TRACE").is_some() {
            ff::util::log::set_level(ff::util::log::Level::Debug);
        }
        for qp in [None, Some(28)] {
            let mut encoder = Encoder::new(128, 64, 60, 1000, choice, qp).unwrap();
            let mut decoder =
                Decoder::new(if choice == "h264_nvenc" { "NVIDIA" } else { "" }).unwrap();
            for i in 0..5 {
                if i == 2 && qp.is_none() {
                    encoder = Encoder::new(128, 64, 60, 500, choice, None).unwrap();
                }
                let mut frame = frame::Video::new(Pixel::BGRA, 128, 64);
                for p in frame.data_mut(0).as_chunks_mut::<4>().0 {
                    p.copy_from_slice(&[20, 100, 200, 255]);
                }
                let packets = encoder.encode(frame, i == 3).unwrap();
                assert_eq!(packets.len(), 1);
                if i == 0 || i == 3 || (i == 2 && qp.is_none()) {
                    assert!(packets[0].0);
                }
                let decoded = decoder.decode(&packets[0].1).unwrap().unwrap();
                if choice == "h264_nvenc" {
                    assert_eq!(decoded.format(), Pixel::CUDA);
                }
                let decoded = decoder.rgba(&decoded).unwrap();
                assert_eq!((decoded.width(), decoded.height()), (128, 64));
                assert!((decoded.data(0)[0] as i32 - 200).abs() < 10);
            }
        }
    }
}
