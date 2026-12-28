use crate::capture_types::SurfaceFormat;
#[cfg(unix)]
use crate::{
    capture_gpu::{GpuFrame, GpuFrameData, SlotLease},
    cuda::{self, CudaGlConverter},
    vaapi::{self, Vendor as VaapiVendor},
};
use anyhow::{Context, Result, bail, ensure};
use ff::{
    codec, encoder,
    format::Pixel,
    frame,
    software::scaling::{context::Context as Scaler, flag::Flags},
};
use ffmpeg_next as ff;
#[cfg(unix)]
use std::{collections::HashMap, ffi::CString};
use std::{collections::VecDeque, ptr};

#[cfg(windows)]
pub struct SlotLease;

#[cfg(windows)]
const AV_CUDA_USE_PRIMARY_CONTEXT: i32 = 1;
#[cfg(unix)]
const AV_CUDA_USE_PRIMARY_CONTEXT: i32 = cuda::AV_CUDA_USE_PRIMARY_CONTEXT;

fn is_eagain(err: &ff::Error) -> bool {
    matches!(err, ff::Error::Other { errno } if *errno == ff::ffi::EAGAIN as i32)
}

fn av_result(code: i32) -> Result<()> {
    if code < 0 {
        bail!(ff::Error::from(code));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    pub fn from_encoder_name(name: &str) -> Self {
        if name.starts_with("av1") || name.contains("av1") {
            Self::Av1
        } else if name.starts_with("hevc") || name.contains("265") {
            Self::Hevc
        } else {
            Self::H264
        }
    }

    pub fn id(self) -> codec::Id {
        match self {
            Self::H264 => codec::Id::H264,
            Self::Hevc => codec::Id::HEVC,
            Self::Av1 => codec::Id::AV1,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum EncodeQuality {
    Fast,
    #[default]
    Balanced,
    High,
}

impl EncodeQuality {
    pub fn parse(s: &str) -> Self {
        match s {
            "fast" => Self::Fast,
            "high" => Self::High,
            _ => Self::Balanced,
        }
    }

    pub fn is_auto(s: &str) -> bool {
        s == "auto"
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Balanced => "balanced",
            Self::High => "high",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EncodeOptions {
    pub bit10: bool,
    pub hdr: bool,
    pub yuv444: bool,
    pub intra_refresh: bool,
    pub quality: EncodeQuality,
}

impl EncodeOptions {
    pub fn surface_format(self) -> SurfaceFormat {
        if self.yuv444 {
            SurfaceFormat::Yuv444p
        } else if self.bit10 || self.hdr {
            SurfaceFormat::P010
        } else {
            SurfaceFormat::Nv12
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodePreference {
    Auto,
    Vaapi,
    Cuda,
    D3d11va,
    Software,
}

impl DecodePreference {
    pub fn from_renderer(renderer: &str) -> Self {
        if let Ok(explicit) = std::env::var("IROH_VIEW_DECODER") {
            match explicit.to_ascii_lowercase().as_str() {
                "vaapi" => return Self::Vaapi,
                "cuda" | "nvdec" => return Self::Cuda,
                "d3d11" | "d3d11va" | "dxva2" => return Self::D3d11va,
                "software" | "sw" | "cpu" => return Self::Software,
                _ => (),
            }
        }
        let lower = renderer.to_ascii_lowercase();
        if cfg!(windows) {
            if lower.contains("nvidia")
                || lower.contains("geforce")
                || lower.contains("quadro")
                || lower.contains("rtx")
            {
                Self::Cuda
            } else {
                Self::D3d11va
            }
        } else if lower.contains("nvidia")
            || lower.contains("geforce")
            || lower.contains("quadro")
            || lower.contains("rtx")
        {
            Self::Cuda
        } else {
            Self::Vaapi
        }
    }
}

struct FramePool(*mut ff::ffi::AVBufferRef);

// SAFETY: AVBufferRef-backed AVHWFramesContext is refcounted and safe to move between threads.
unsafe impl Send for FramePool {}

impl FramePool {
    unsafe fn new(
        device: *mut ff::ffi::AVBufferRef,
        hw_format: Pixel,
        width: u32,
        height: u32,
        sw_format: Pixel,
        pool_size: i32,
    ) -> Result<Self> {
        unsafe {
            let pool = Self(ff::ffi::av_hwframe_ctx_alloc(device));
            ensure!(!pool.0.is_null(), "cannot allocate GPU frame pool");
            let context = (*pool.0).data.cast::<ff::ffi::AVHWFramesContext>();
            (*context).format = hw_format.into();
            (*context).sw_format = sw_format.into();
            (*context).width = width as i32;
            (*context).height = height as i32;
            (*context).initial_pool_size = pool_size;
            av_result(ff::ffi::av_hwframe_ctx_init(pool.0))?;
            Ok(pool)
        }
    }

    fn alloc_frame(&self) -> Result<frame::Video> {
        let mut gpu = frame::Video::empty();
        unsafe {
            av_result(ff::ffi::av_hwframe_get_buffer(self.0, gpu.as_mut_ptr(), 0))?;
        }
        Ok(gpu)
    }

    fn upload(&self, input: &frame::Video) -> Result<frame::Video> {
        let mut gpu = self.alloc_frame()?;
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

#[cfg(unix)]
struct VaapiConverter {
    graph: ff::filter::Graph,
    input: FramePool,
    // Cache DMA-BUF -> VAAPI surface mappings per capture slot to avoid 60 Hz DRM PRIME re-imports.
    mapped_slots: HashMap<u64, frame::Video>,
}

// SAFETY: VaapiConverter is owned exclusively by one thread at a time (either the capture thread
// or the encoder thread) and uses its own AVFilterGraph + VAContextID.
#[cfg(unix)]
unsafe impl Send for VaapiConverter {}

#[cfg(unix)]
impl VaapiConverter {
    unsafe fn new(
        device: *mut ff::ffi::AVBufferRef,
        width: u32,
        height: u32,
        fps: u32,
        surface_format: SurfaceFormat,
        hdr: bool,
    ) -> Result<Self> {
        let input = unsafe { FramePool::new(device, Pixel::VAAPI, width, height, Pixel::BGRA, 4)? };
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
        let out_fmt = match surface_format {
            SurfaceFormat::Nv12 => "nv12",
            SurfaceFormat::P010 => "p010",
            SurfaceFormat::Yuv444p => "yuv444p",
        };
        let out_matrix = if hdr { "bt2020nc" } else { "bt709" };
        let filter_desc =
            format!("scale_vaapi=format={out_fmt}:mode=fast:out_color_matrix={out_matrix}:out_range=limited");
        graph.output("in", 0)?.input("out", 0)?.parse(&filter_desc)?;
        unsafe {
            let g = graph.as_mut_ptr();
            for i in 0..(*g).nb_filters as usize {
                let f = *(*g).filters.add(i);
                if !f.is_null() {
                    (*f).extra_hw_frames = 4;
                }
            }
        }
        graph.validate()?;
        Ok(Self {
            graph,
            input,
            mapped_slots: HashMap::new(),
        })
    }

    fn convert(&mut self, input: &frame::Video) -> Result<frame::Video> {
        self.graph.get("in").unwrap().source().add(input)?;
        let mut output = frame::Video::empty();
        self.graph.get("out").unwrap().sink().frame(&mut output)?;
        Ok(output)
    }

    fn convert_dmabuf(
        &mut self,
        slot_id: u64,
        input: &frame::Video,
        pts: i64,
    ) -> Result<(frame::Video, std::time::Duration, std::time::Duration)> {
        let import_start = std::time::Instant::now();
        let key = if slot_id == 0 { u64::MAX } else { slot_id };
        if slot_id == 0 || !self.mapped_slots.contains_key(&key) {
            if self.mapped_slots.len() >= 16 {
                self.mapped_slots.clear();
            }
            let mut gpu = frame::Video::empty();
            gpu.set_format(Pixel::VAAPI);
            unsafe {
                (*gpu.as_mut_ptr()).hw_frames_ctx = ff::ffi::av_buffer_ref(self.input.0);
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
            gpu.set_color_space(ff::color::Space::RGB);
            gpu.set_color_range(ff::color::Range::JPEG);
            self.mapped_slots.insert(key, gpu);
        }
        let import_dur = import_start.elapsed();
        let gpu = self.mapped_slots.get_mut(&key).unwrap();
        gpu.set_pts(Some(pts));
        let conv_start = std::time::Instant::now();
        self.graph.get("in").unwrap().source().add(gpu)?;
        let mut output = frame::Video::empty();
        self.graph.get("out").unwrap().sink().frame(&mut output)?;
        let conv_dur = conv_start.elapsed();
        Ok((output, import_dur, conv_dur))
    }
}

#[cfg(unix)]
enum GpuConverter {
    Vaapi(VaapiConverter),
    Cuda {
        converter: CudaGlConverter,
        nv12_pool: FramePool,
    },
}

#[cfg(windows)]
enum GpuConverter {}

fn is_vaapi_encoder(name: &str) -> bool {
    name.ends_with("_vaapi")
}

fn is_qsv_encoder(name: &str) -> bool {
    name.ends_with("_qsv")
}

fn is_nvenc_encoder(name: &str) -> bool {
    name.ends_with("_nvenc")
}

fn is_amf_encoder(name: &str) -> bool {
    name.ends_with("_amf")
}

fn is_mf_encoder(name: &str) -> bool {
    name.ends_with("_mf")
}

#[cfg(unix)]
fn vaapi_attempts(
    vendor: VaapiVendor,
    codec: VideoCodec,
    caps: vaapi::EncodeCaps,
    qp: Option<u8>,
) -> Vec<(bool, &'static str)> {
    let mut attempts: Vec<(bool, &'static str)> = Vec::new();
    let mut push = |lp: bool, rc: &'static str| {
        if !attempts.contains(&(lp, rc)) {
            attempts.push((lp, rc));
        }
    };
    if qp.is_some() {
        if vendor == VaapiVendor::Intel && caps.entrypoint_low_power {
            push(true, "CQP");
        }
        push(false, "CQP");
        return attempts;
    }
    match vendor {
        VaapiVendor::Intel => {
            // Match Sunshine: prefer low-power VDENC + VBR with single-frame VBV, then CBR,
            // falling back to the normal entrypoint when HuC firmware is absent.
            if caps.entrypoint_low_power {
                if caps.lp_vbr {
                    push(true, "VBR");
                }
                if caps.lp_cbr {
                    push(true, "CBR");
                }
            }
            if caps.normal_vbr {
                push(false, "VBR");
            }
            if caps.normal_cbr {
                push(false, "CBR");
            }
            push(false, "CBR");
        }
        VaapiVendor::Amd | VaapiVendor::Other => {
            // Match Sunshine: AMD AV1 is whitelisted for VBR + 1-frame VBV; H.264/HEVC use CBR + 1s VBV.
            if codec == VideoCodec::Av1 && caps.normal_vbr {
                push(false, "VBR");
            }
            if caps.normal_cbr {
                push(false, "CBR");
            }
            if caps.normal_vbr {
                push(false, "VBR");
            }
            push(false, "CBR");
        }
    }
    attempts
}

pub struct PreparedFrame {
    pub frame: frame::Video,
    pub lease: Option<SlotLease>,
    pub import_dur: Option<std::time::Duration>,
    pub convert_dur: Option<std::time::Duration>,
    pub upload_dur: Option<std::time::Duration>,
}

/// Captures/converts raw GPU DMA-BUF or CPU BGRA frames into encoder-ready surfaces.
/// Can be separated from [`Encoder`] via [`Encoder::take_preparer`] to overlap GPU conversion
/// with hardware video encoding across two threads.
pub struct Preparer {
    name: String,
    encoder_format: Pixel,
    hdr: bool,
    converter: Option<GpuConverter>,
    cuda_pool: Option<FramePool>,
    vaapi_upload_pool: Option<FramePool>,
    qsv_frames_pool: Option<FramePool>,
    scaler: Option<Scaler>,
    sequence: i64,
}

// SAFETY: Preparer is owned exclusively by a single thread at a time; SwsContext and FFmpeg
// filter graphs have no thread affinity once moved cleanly between threads.
unsafe impl Send for Preparer {}

impl Preparer {
    pub fn gpu_conversion(&self) -> bool {
        self.converter.is_some()
    }

    pub fn prefers_x11_glx_pixmap(&self) -> bool {
        #[cfg(unix)]
        {
            matches!(
                self.converter,
                Some(GpuConverter::Cuda { ref converter, .. }) if converter.supports_x11_pixmap()
            )
        }
        #[cfg(windows)]
        {
            false
        }
    }

    #[cfg(unix)]
    fn map_vaapi_to_qsv(&self, input: &frame::Video) -> Result<frame::Video> {
        let qsv_pool = self
            .qsv_frames_pool
            .as_ref()
            .context("QSV derived frame pool missing")?;
        let mut mapped = frame::Video::empty();
        mapped.set_format(Pixel::QSV);
        unsafe {
            (*mapped.as_mut_ptr()).hw_frames_ctx = ff::ffi::av_buffer_ref(qsv_pool.0);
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
        Ok(mapped)
    }

    #[cfg(unix)]
    pub fn prepare_gpu(&mut self, input: GpuFrame) -> Result<PreparedFrame> {
        let GpuFrame {
            data,
            slot_id,
            lease,
        } = input;
        let pts = self.sequence;
        self.sequence += 1;
        match self.converter.as_mut() {
            Some(GpuConverter::Vaapi(vpp)) => {
                let GpuFrameData::DrmPrime(frame) = data else {
                    bail!("VAAPI converter requires DRM PRIME DMA-BUF frames");
                };
                let (mut converted, mut import_dur, convert_dur) =
                    vpp.convert_dmabuf(slot_id, &frame, pts)?;
                if is_qsv_encoder(&self.name) && converted.format() != Pixel::QSV {
                    let t0 = std::time::Instant::now();
                    converted = self.map_vaapi_to_qsv(&converted)?;
                    import_dur += t0.elapsed();
                }
                Ok(PreparedFrame {
                    frame: converted,
                    lease,
                    import_dur: Some(import_dur),
                    convert_dur: Some(convert_dur),
                    upload_dur: None,
                })
            }
            Some(GpuConverter::Cuda {
                converter,
                nv12_pool,
            }) => {
                let start = std::time::Instant::now();
                let mut cuda_frame = nv12_pool.alloc_frame()?;
                match data {
                    GpuFrameData::DrmPrime(frame) => {
                        converter.convert_dmabuf(slot_id, &frame, &mut cuda_frame)?;
                    }
                    GpuFrameData::X11Pixmap {
                        pixmap,
                        depth,
                        keep_alive,
                    } => {
                        converter.convert_x11_pixmap(
                            slot_id,
                            pixmap,
                            depth,
                            keep_alive,
                            &mut cuda_frame,
                        )?;
                    }
                }
                let import_dur = start.elapsed();
                cuda_frame.set_color_space(if self.hdr {
                    ff::color::Space::BT2020NCL
                } else {
                    ff::color::Space::BT709
                });
                cuda_frame.set_color_range(ff::color::Range::MPEG);
                Ok(PreparedFrame {
                    frame: cuda_frame,
                    lease,
                    import_dur: Some(import_dur),
                    convert_dur: None,
                    upload_dur: None,
                })
            }
            None => bail!("GPU conversion unavailable"),
        }
    }

    pub fn prepare_cpu(&mut self, mut input: frame::Video) -> Result<PreparedFrame> {
        let pts = self.sequence;
        self.sequence += 1;
        let mut convert_dur = None;
        let mut upload_dur = None;

        let is_hw = matches!(input.format(), Pixel::VAAPI | Pixel::CUDA);
        #[cfg(unix)]
        if !is_hw {
            match self.converter.as_mut() {
                Some(GpuConverter::Vaapi(vpp)) => {
                    let converted = (|| -> Result<_> {
                        let t0 = std::time::Instant::now();
                        let mut gpu = vpp.input.upload(&input)?;
                        upload_dur = Some(t0.elapsed());
                        gpu.set_pts(Some(pts));
                        gpu.set_color_space(ff::color::Space::RGB);
                        gpu.set_color_range(ff::color::Range::JPEG);
                        let t1 = std::time::Instant::now();
                        let output = vpp.convert(&gpu)?;
                        convert_dur = Some(t1.elapsed());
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
                Some(GpuConverter::Cuda {
                    converter,
                    nv12_pool,
                }) => {
                    let converted = (|| -> Result<_> {
                        let t0 = std::time::Instant::now();
                        let mut cuda_frame = nv12_pool.alloc_frame()?;
                        converter.convert_bgra(&input, &mut cuda_frame)?;
                        cuda_frame.set_color_space(if self.hdr {
                            ff::color::Space::BT2020NCL
                        } else {
                            ff::color::Space::SMPTE170M
                        });
                        cuda_frame.set_color_range(ff::color::Range::MPEG);
                        convert_dur = Some(t0.elapsed());
                        Ok(cuda_frame)
                    })();
                    match converted {
                        Ok(output) => input = output,
                        Err(e) => {
                            eprintln!(
                                "NVIDIA CUDA-GL color conversion failed; using CPU conversion: {e:#}"
                            );
                            if let Some(GpuConverter::Cuda { nv12_pool, .. }) =
                                self.converter.take()
                            {
                                self.cuda_pool = Some(nv12_pool);
                            }
                        }
                    }
                }
                None => (),
            }
        }
        #[cfg(windows)]
        let _ = (is_hw, pts, self.hdr, &self.vaapi_upload_pool, &self.qsv_frames_pool);
        let is_hw = matches!(input.format(), Pixel::VAAPI | Pixel::CUDA | Pixel::QSV);
        if !is_hw
            && let Some(scaler) = &mut self.scaler
        {
            let t0 = std::time::Instant::now();
            let mut output = frame::Video::empty();
            scaler.run(&input, &mut output)?;
            output.set_color_space(ff::color::Space::BT709);
            output.set_color_range(ff::color::Range::MPEG);
            input = output;
            convert_dur = Some(t0.elapsed());
        }
        let mut import_dur = None;
        #[cfg(unix)]
        if (is_vaapi_encoder(&self.name) || is_qsv_encoder(&self.name))
            && !matches!(input.format(), Pixel::VAAPI | Pixel::QSV)
        {
            if let Some(pool) = &self.vaapi_upload_pool {
                let t0 = std::time::Instant::now();
                input = pool.upload(&input)?;
                upload_dur = Some(t0.elapsed());
            }
        } else if is_nvenc_encoder(&self.name)
            && self.encoder_format == Pixel::CUDA
            && input.format() != Pixel::CUDA
            && let Some(pool) = &self.cuda_pool
        {
            let t0 = std::time::Instant::now();
            input = pool.upload(&input)?;
            upload_dur = Some(t0.elapsed());
        }
        #[cfg(windows)]
        if is_nvenc_encoder(&self.name)
            && self.encoder_format == Pixel::CUDA
            && input.format() != Pixel::CUDA
            && let Some(pool) = &self.cuda_pool
        {
            let t0 = std::time::Instant::now();
            input = pool.upload(&input)?;
            upload_dur = Some(t0.elapsed());
        }
        #[cfg(unix)]
        if is_qsv_encoder(&self.name) && input.format() != Pixel::QSV {
            let t0 = std::time::Instant::now();
            input = self.map_vaapi_to_qsv(&input)?;
            import_dur = Some(t0.elapsed());
        }
        #[cfg(windows)]
        let _ = &mut import_dur;
        Ok(PreparedFrame {
            frame: input,
            lease: None,
            import_dur,
            convert_dur,
            upload_dur,
        })
    }
}

pub struct Encoder {
    pub name: String,
    pub qp: Option<u8>,
    pub low_power: bool,
    pub bitrate: u32,
    fps: u32,
    quality: EncodeQuality,
    encoder: encoder::Video,
    preparer: Option<Preparer>,
    capture_leases: VecDeque<(i64, SlotLease)>,
    sequence: i64,
    pub color_convert: crate::metrics::Samples,
    pub hw_upload: crate::metrics::Samples,
    pub hw_import: crate::metrics::Samples,
    pub submit: crate::metrics::Samples,
    pub receive: crate::metrics::Samples,
    pub frame_bytes: crate::metrics::ScalarSamples,
    pub encoded_qp: crate::metrics::ScalarSamples,
    pub keyframes: u64,
    pub last_packet_bytes: usize,
    pub last_packet_qp: Option<f64>,
}

fn packet_qp(packet: &ff::Packet) -> Option<f64> {
    use ff::packet::Ref as _;
    unsafe {
        let mut size: usize = 0;
        let ptr = ff::ffi::av_packet_get_side_data(
            packet.as_ptr(),
            ff::ffi::AVPacketSideDataType::AV_PKT_DATA_QUALITY_STATS,
            &mut size,
        );
        if ptr.is_null() || size < 4 {
            return None;
        }
        let bytes = std::slice::from_raw_parts(ptr, 4);
        let quality = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if quality == 0 {
            return None;
        }
        let qp = f64::from(quality) / f64::from(ff::ffi::FF_QP2LAMBDA);
        (qp.is_finite() && (0.0..=100.0).contains(&qp)).then_some(qp)
    }
}

fn nvenc_vbv_ms(quality: EncodeQuality) -> i64 {
    match quality {
        EncodeQuality::Fast => 100,
        // 500 ms VBV window (0-frame latency: delay=0, surfaces=1, zerolatency=1) gives 4K
        // full-screen scene cuts (e.g. switching dense terminals) burst headroom instead of
        // crushing them to QP 45+ while keeping sustained bitrate capped at rc_max_rate.
        EncodeQuality::Balanced | EncodeQuality::High => 500,
    }
}

fn nvenc_vbv_bits(bps: i64, fps: u32, quality: EncodeQuality) -> i32 {
    (bps * nvenc_vbv_ms(quality) / 1000)
        .max(bps / i64::from(fps.max(1)) * 2)
        .clamp(16_384, i32::MAX as i64) as i32
}

fn x264_vbv_bits(bps: i64, fps: u32) -> i32 {
    (bps / 2)
        .max(bps / i64::from(fps.max(1)) * 2)
        .clamp(16_384, i32::MAX as i64) as i32
}

#[cfg(windows)]
fn windows_primary_gpu_vendor() -> Option<u32> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let desc = adapter.GetDesc1().ok()?;
        Some(desc.VendorId)
    }
}

#[cfg(windows)]
fn auto_candidates_windows(width: u32, height: u32, opts: EncodeOptions) -> Vec<&'static str> {
    let w = width & !1;
    let h = height & !1;
    let vendor = windows_primary_gpu_vendor();
    let mut order: Vec<&'static str> = Vec::new();
    let use_hevc_first = opts.bit10 || opts.hdr || opts.yuv444 || w > 4096 || h > 4096;
    if use_hevc_first {
        match vendor {
            Some(0x10de) => order.extend(["hevc_nvenc", "av1_nvenc", "hevc_amf", "hevc_qsv", "hevc_mf"]),
            Some(0x1002) => order.extend(["hevc_amf", "av1_amf", "hevc_nvenc", "hevc_qsv", "hevc_mf"]),
            Some(0x8086) => order.extend(["hevc_qsv", "av1_qsv", "hevc_nvenc", "hevc_amf", "hevc_mf"]),
            _ => order.extend(["hevc_nvenc", "hevc_amf", "hevc_qsv", "hevc_mf"]),
        }
        if !(opts.bit10 || opts.hdr) {
            order.push("libx264");
        }
    } else {
        match vendor {
            Some(0x10de) => order.extend(["h264_nvenc", "h264_amf", "h264_qsv", "h264_mf", "libx264"]),
            Some(0x1002) => order.extend(["h264_amf", "h264_nvenc", "h264_qsv", "h264_mf", "libx264"]),
            Some(0x8086) => order.extend(["h264_qsv", "h264_nvenc", "h264_amf", "h264_mf", "libx264"]),
            _ => order.extend(["h264_nvenc", "h264_amf", "h264_qsv", "h264_mf", "libx264"]),
        }
    }
    order
}

#[allow(dead_code)]
fn auto_candidates(
    width: u32,
    height: u32,
    prefer_nvenc: bool,
    opts: EncodeOptions,
) -> Vec<&'static str> {
    let w = width & !1;
    let h = height & !1;
    if opts.bit10 || opts.hdr || opts.yuv444 {
        if prefer_nvenc {
            vec!["hevc_nvenc", "hevc_vaapi", "av1_nvenc", "av1_vaapi"]
        } else {
            vec!["hevc_vaapi", "hevc_nvenc", "av1_vaapi", "av1_nvenc"]
        }
    } else if w > 4096 || h > 4096 {
        // Hardware H.264 encoders/decoders (NVENC/VAAPI/QSV) max out at 4096x4096;
        // HEVC/AV1 hardware codecs support up to 8192x8192 (e.g. dual-4K 7680x2160 layouts).
        if prefer_nvenc {
            vec!["hevc_nvenc", "av1_nvenc", "hevc_vaapi", "av1_vaapi", "libx264"]
        } else {
            vec!["hevc_vaapi", "av1_vaapi", "hevc_nvenc", "av1_nvenc", "libx264"]
        }
    } else if prefer_nvenc {
        vec!["h264_nvenc", "h264_vaapi", "libx264"]
    } else {
        vec!["h264_vaapi", "h264_nvenc", "libx264"]
    }
}

impl Encoder {
    #[cfg(test)]
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        choice: &str,
        qp: Option<u8>,
    ) -> Result<Self> {
        Self::new_with_options(
            width,
            height,
            fps,
            bitrate,
            choice,
            qp,
            EncodeOptions::default(),
        )
    }

    pub fn new_with_options(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        choice: &str,
        qp: Option<u8>,
        opts: EncodeOptions,
    ) -> Result<Self> {
        Self::new_with_options_and_glx(width, height, fps, bitrate, choice, qp, opts, false)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_options_and_glx(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        choice: &str,
        qp: Option<u8>,
        opts: EncodeOptions,
        prefer_x11_glx: bool,
    ) -> Result<Self> {
        #[cfg(unix)]
        let prefer_nvenc = std::env::var("IROH_VIEW_PREFER_NVENC").as_deref() == Ok("1")
            || crate::capture_gpu::x11_drm_vendor() == Some(0x10de);
        #[cfg(unix)]
        let candidates: Vec<&str> = match choice {
            "auto" => auto_candidates(width, height, prefer_nvenc, opts),
            "hevc" => {
                if prefer_nvenc {
                    vec!["hevc_nvenc", "hevc_vaapi"]
                } else {
                    vec!["hevc_vaapi", "hevc_nvenc"]
                }
            }
            "av1" => {
                if prefer_nvenc {
                    vec!["av1_nvenc", "av1_vaapi"]
                } else {
                    vec!["av1_vaapi", "av1_nvenc"]
                }
            }
            other => vec![other],
        };
        #[cfg(windows)]
        let candidates: Vec<&str> = match choice {
            "auto" => auto_candidates_windows(width, height, opts),
            "hevc" => vec!["hevc_nvenc", "hevc_amf", "hevc_qsv", "hevc_mf"],
            "av1" => vec!["av1_nvenc", "av1_amf", "av1_qsv"],
            other => vec![other],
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
        let rate_desc = qp.map_or_else(
            || format!("target {bitrate} kbit/s"),
            |qp| format!("QP {qp}, uncapped bitrate"),
        );
        #[cfg(unix)]
        type VaapiCfg<'a> = Option<(Option<&'a str>, VaapiVendor, &'a str, u32)>;
        #[cfg(windows)]
        type VaapiCfg<'a> = Option<(&'a str,)>;

        let try_open = |errors: &mut Vec<String>,
                        name: &str,
                        candidate: String,
                        low_power: bool,
                        vaapi_cfg: VaapiCfg<'_>|
         -> Option<Self> {
            eprintln!("Encoder probe: {candidate}");
            match Self::open(
                width,
                height,
                fps,
                bitrate,
                name,
                qp,
                opts,
                low_power,
                vaapi_cfg,
                prefer_x11_glx,
            ) {
                Ok(encoder) => {
                    let vbv_kb = encoder.vbv_bytes() / 1024;
                    if vbv_kb > 0 && qp.is_none() {
                        let rc = if is_nvenc_encoder(name) { "vbr" } else { "cbr" };
                        eprintln!(
                            "Encoder ready: {candidate}; {rate_desc}, rc {rc}, vbv {vbv_kb} KB"
                        );
                    } else {
                        eprintln!("Encoder ready: {candidate}; {rate_desc}");
                    }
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
            #[cfg(unix)]
            {
                let vcodec = VideoCodec::from_encoder_name(name);
                let qsv_equiv = match vcodec {
                    VideoCodec::H264 => "h264_qsv",
                    VideoCodec::Hevc => "hevc_qsv",
                    VideoCodec::Av1 => "av1_qsv",
                };
                if is_vaapi_encoder(name) {
                    let devices = vaapi::discover_encode_devices(
                        vcodec,
                        opts.bit10 || opts.hdr,
                        opts.yuv444,
                    );
                    if devices.is_empty() {
                        let modes: &[bool] = if qp.is_some() { &[true, false] } else { &[false] };
                        let rc = if qp.is_some() { "CQP" } else { "CBR" };
                        for &low_power in modes {
                            if let Some(encoder) = try_open(
                                &mut errors,
                                name,
                                format!("{name} low_power={low_power}"),
                                low_power,
                                Some((None, VaapiVendor::Other, rc, 1)),
                            ) {
                                return Ok(encoder);
                            }
                        }
                        continue;
                    }
                    for (dev, caps) in devices {
                        if !caps.entrypoint_normal && !caps.entrypoint_low_power {
                            let error = format!(
                                "{name} ({}): no VAAPI encode entrypoint for {}",
                                dev.path,
                                vcodec.label()
                            );
                            eprintln!("Encoder probe unavailable: {error}");
                            errors.push(error);
                            continue;
                        }
                        let mut tried_qsv = false;
                        for (low_power, rc_mode) in vaapi_attempts(dev.vendor, vcodec, caps, qp) {
                            if matches!(choice, "auto" | "hevc" | "av1")
                                && dev.vendor == VaapiVendor::Intel
                                && !low_power
                                && qp.is_none()
                                && !tried_qsv
                            {
                                tried_qsv = true;
                                if let Some(encoder) = try_open(
                                    &mut errors,
                                    qsv_equiv,
                                    qsv_equiv.to_owned(),
                                    false,
                                    Some((Some(&dev.path), dev.vendor, "CBR", caps.max_slices)),
                                ) {
                                    return Ok(encoder);
                                }
                            }
                            if let Some(encoder) = try_open(
                                &mut errors,
                                name,
                                format!("{name} ({}, lp={low_power}, rc={rc_mode})", dev.path),
                                low_power,
                                Some((Some(&dev.path), dev.vendor, rc_mode, caps.max_slices)),
                            ) {
                                return Ok(encoder);
                            }
                        }
                    }
                } else if is_qsv_encoder(name) {
                    let intel_dev = vaapi::discover_devices()
                        .into_iter()
                        .find(|d| d.vendor == VaapiVendor::Intel);
                    let path = intel_dev.as_ref().map(|d| d.path.as_str());
                    if let Some(encoder) = try_open(
                        &mut errors,
                        name,
                        name.to_owned(),
                        false,
                        Some((path, VaapiVendor::Intel, "CBR", 1)),
                    ) {
                        return Ok(encoder);
                    }
                } else if let Some(encoder) =
                    try_open(&mut errors, name, name.to_owned(), false, None)
                {
                    return Ok(encoder);
                }
            }
            #[cfg(windows)]
            {
                if let Some(encoder) = try_open(&mut errors, name, name.to_owned(), false, None) {
                    return Ok(encoder);
                }
            }
        }
        bail!("no usable encoder: {}", errors.join("; "))
    }

    #[allow(clippy::too_many_arguments)]
    fn open(
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        name: &str,
        qp: Option<u8>,
        opts: EncodeOptions,
        low_power: bool,
        #[cfg(unix)] vaapi_cfg: Option<(Option<&str>, VaapiVendor, &str, u32)>,
        #[cfg(windows)] _vaapi_cfg: Option<(&str,)>,
        prefer_x11_glx: bool,
    ) -> Result<Self> {
        let width = width & !1;
        let height = height & !1;
        let vcodec = VideoCodec::from_encoder_name(name);
        let surface_format = opts.surface_format();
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
        // Infinite GOP like Sunshine: IDRs are emitted at stream start and on explicit recovery,
        // avoiding massive 4K keyframe bursts every second.
        if is_vaapi_encoder(name) {
            encoder.set_gop(32767);
        } else if is_nvenc_encoder(name) {
            encoder.set_gop(u32::from(u16::MAX));
        } else if is_qsv_encoder(name) {
            encoder.set_gop(fps);
        } else {
            encoder.set_gop(fps * 10);
        }

        let mut options = ff::Dictionary::new();
        let mut converter = None;
        let mut cuda_pool = None;
        let mut vaapi_upload_pool = None;
        let mut qsv_frames_pool = None;

        let target_sw_pixel = if is_vaapi_encoder(name)
            || is_qsv_encoder(name)
            || is_nvenc_encoder(name)
            || is_amf_encoder(name)
            || is_mf_encoder(name)
        {
            if is_mf_encoder(name) {
                Pixel::NV12
            } else {
                surface_format.sw_pixel()
            }
        } else if opts.yuv444 {
            Pixel::YUV444P
        } else {
            Pixel::YUV420P
        };

        unsafe {
            let ctx = encoder.as_mut_ptr();
            (*ctx).thread_count = 1;
            (*ctx).flags |= (ff::ffi::AV_CODEC_FLAG_LOW_DELAY
                | ff::ffi::AV_CODEC_FLAG_CLOSED_GOP) as i32;
            if opts.hdr {
                (*ctx).color_primaries = ff::ffi::AVColorPrimaries::AVCOL_PRI_BT2020;
                (*ctx).color_trc = ff::ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084;
                (*ctx).colorspace = ff::ffi::AVColorSpace::AVCOL_SPC_BT2020_NCL;
                (*ctx).color_range = ff::ffi::AVColorRange::AVCOL_RANGE_MPEG;
            } else {
                (*ctx).color_primaries = ff::ffi::AVColorPrimaries::AVCOL_PRI_BT709;
                (*ctx).color_trc = ff::ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
                (*ctx).colorspace = ff::ffi::AVColorSpace::AVCOL_SPC_BT709;
                (*ctx).color_range = ff::ffi::AVColorRange::AVCOL_RANGE_MPEG;
            }

            #[cfg(unix)]
            let handled_unix_vaapi_qsv = if is_vaapi_encoder(name) || is_qsv_encoder(name) {
                let (dev_path, vendor, rc_mode, _max_slices) = vaapi_cfg.unwrap_or((
                    None,
                    VaapiVendor::Other,
                    if qp.is_some() { "CQP" } else { "CBR" },
                    1,
                ));
                if is_qsv_encoder(name) {
                    encoder.set_format(Pixel::QSV);
                    let qsv_preset = match opts.quality {
                        EncodeQuality::Fast => "veryfast",
                        EncodeQuality::Balanced => "veryfast",
                        EncodeQuality::High => "fast",
                    };
                    options.set("preset", qsv_preset);
                    options.set("async_depth", "1");
                    options.set("low_power", "0");
                    options.set("extbrc", if qp.is_some() { "0" } else { "1" });
                    options.set("look_ahead", "0");
                    options.set("look_ahead_depth", "0");
                    options.set("adaptive_i", "0");
                    options.set("adaptive_b", "0");
                    options.set("forced_idr", "1");
                    options.set("repeat_pps", "1");
                    if let Some(qp) = qp {
                        (*ctx).flags |= ff::ffi::AV_CODEC_FLAG_QSCALE as i32;
                        (*ctx).global_quality = i32::from(qp) * ff::ffi::FF_QP2LAMBDA;
                    } else {
                        let bps = i64::from(bitrate) * 1000;
                        (*ctx).rc_max_rate = bps;
                        (*ctx).rc_buffer_size = (bps / 4)
                            .max(bps / i64::from(fps.max(1)) * 2)
                            .clamp(32_768, i32::MAX as i64) as i32;
                    }
                } else {
                    encoder.set_format(Pixel::VAAPI);
                    options.set("async_depth", "1");
                    options.set("idr_interval", &i32::MAX.to_string());
                    if vcodec != VideoCodec::Av1 {
                        options.set("sei", "0");
                    }
                    options.set("rc_mode", rc_mode);
                    if low_power {
                        options.set("low_power", "1");
                    }
                    if vcodec == VideoCodec::Hevc {
                        if opts.yuv444 {
                            options.set("profile", "rext");
                        } else if opts.bit10 || opts.hdr {
                            options.set("profile", "main10");
                        }
                    } else if vcodec == VideoCodec::H264 && !opts.yuv444 {
                        options.set("profile", "high");
                    }
                    if qp.is_none() {
                        let bps = i64::from(bitrate) * 1000;
                        (*ctx).rc_max_rate = bps;
                        if vendor == VaapiVendor::Intel || vcodec == VideoCodec::Av1 {
                            let vbv = (bps / 2).max(bps / i64::from(fps.max(1)) * 2)
                                .clamp(32_768, i32::MAX as i64) as i32;
                            (*ctx).rc_buffer_size = vbv;
                            (*ctx).rc_initial_buffer_occupancy = vbv;
                        } else {
                            let vbv = bps.clamp(65_536, i32::MAX as i64) as i32;
                            (*ctx).rc_buffer_size = vbv;
                            (*ctx).rc_initial_buffer_occupancy = vbv;
                        }
                    }
                }
                let c_device = dev_path.map(CString::new).transpose()?;
                let mut device = ptr::null_mut();
                av_result(ff::ffi::av_hwdevice_ctx_create(
                    &mut device,
                    ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    c_device.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                    ptr::null_mut(),
                    0,
                ))?;
                (*ctx).hw_device_ctx = device;
                if std::env::var("IROH_VIEW_GPU_CONVERT").as_deref() != Ok("0") {
                    match VaapiConverter::new(device, width, height, fps, surface_format, opts.hdr)
                    {
                        Ok(vpp) => converter = Some(GpuConverter::Vaapi(vpp)),
                        Err(e) => eprintln!("VAAPI color conversion unavailable: {e:#}"),
                    }
                }
                let frames = ff::ffi::av_hwframe_ctx_alloc(device);
                ensure!(!frames.is_null(), "cannot allocate GPU frame pool");
                (*ctx).hw_frames_ctx = frames;
                let frames_ctx = (*frames).data.cast::<ff::ffi::AVHWFramesContext>();
                (*frames_ctx).format = Pixel::VAAPI.into();
                (*frames_ctx).sw_format = surface_format.sw_pixel().into();
                (*frames_ctx).width = width as i32;
                (*frames_ctx).height = height as i32;
                (*frames_ctx).initial_pool_size = 6;
                av_result(ff::ffi::av_hwframe_ctx_init(frames))?;
                if is_qsv_encoder(name) {
                    let mut qsv_device = ptr::null_mut();
                    av_result(ff::ffi::av_hwdevice_ctx_create_derived(
                        &mut qsv_device,
                        ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_QSV,
                        device,
                        0,
                    ))?;
                    ff::ffi::av_buffer_unref(&mut (*ctx).hw_device_ctx);
                    (*ctx).hw_device_ctx = qsv_device;
                    let source = if let Some(GpuConverter::Vaapi(vpp)) = &mut converter {
                        ff::ffi::av_buffersink_get_hw_frames_ctx(
                            vpp.graph.get("out").unwrap().as_ptr(),
                        )
                    } else {
                        frames
                    };
                    ensure!(!source.is_null(), "QSV requires a VAAPI input pool");
                    let upload_ref = ff::ffi::av_buffer_ref(source);
                    ensure!(!upload_ref.is_null(), "cannot reference QSV VAAPI input pool");
                    vaapi_upload_pool = Some(FramePool(upload_ref));
                    let mut qsv_frames = ptr::null_mut();
                    av_result(ff::ffi::av_hwframe_ctx_create_derived(
                        &mut qsv_frames,
                        Pixel::QSV.into(),
                        qsv_device,
                        source,
                        ff::ffi::AV_HWFRAME_MAP_READ as i32,
                    ))?;
                    ff::ffi::av_buffer_unref(&mut (*ctx).hw_frames_ctx);
                    (*ctx).hw_frames_ctx = qsv_frames;
                    let qsv_ref = ff::ffi::av_buffer_ref(qsv_frames);
                    ensure!(!qsv_ref.is_null(), "cannot reference QSV frame pool");
                    qsv_frames_pool = Some(FramePool(qsv_ref));
                } else {
                    let upload_ref = ff::ffi::av_buffer_ref(frames);
                    ensure!(!upload_ref.is_null(), "cannot reference VAAPI frame pool");
                    vaapi_upload_pool = Some(FramePool(upload_ref));
                }
                true
            } else {
                false
            };
            #[cfg(windows)]
            let handled_unix_vaapi_qsv = {
                let _ = (low_power, &mut vaapi_upload_pool, &mut qsv_frames_pool, &mut converter, prefer_x11_glx);
                if is_vaapi_encoder(name) {
                    bail!("VAAPI encoder '{name}' is Linux-only");
                }
                false
            };

            if handled_unix_vaapi_qsv {
                // Already configured above.
            } else if is_amf_encoder(name) {
                encoder.set_format(target_sw_pixel);
                options.set("usage", "ultralowlatency");
                let amf_q = match opts.quality {
                    EncodeQuality::Fast => "speed",
                    EncodeQuality::Balanced => "balanced",
                    EncodeQuality::High => "quality",
                };
                options.set("quality", amf_q);
                options.set("header_insertion_mode", "idr");
                if let Some(qp) = qp {
                    options.set("rc", "cqp");
                    options.set("qp_i", &qp.to_string());
                    options.set("qp_p", &qp.to_string());
                } else {
                    options.set("rc", "cbr");
                    let bps = i64::from(bitrate) * 1000;
                    (*ctx).rc_max_rate = bps;
                    (*ctx).rc_buffer_size = (bps / 2).clamp(32_768, i32::MAX as i64) as i32;
                }
            } else if is_mf_encoder(name) {
                encoder.set_format(Pixel::NV12);
                options.set("rate_control", "cbr");
                options.set("scenario", "display_remoting");
                // Require a hardware MFT so CPU-only hosts/VMs fall back to zero-latency
                // libx264 instead of Microsoft's multi-frame-buffering software MFT.
                options.set("hw_encoding", "1");
            } else if is_qsv_encoder(name) {
                encoder.set_format(target_sw_pixel);
                options.set("preset", "veryfast");
                options.set("async_depth", "1");
                options.set("look_ahead", "0");
                options.set("forced_idr", "1");
                options.set("repeat_pps", "1");
                if let Some(qp) = qp {
                    (*ctx).flags |= ff::ffi::AV_CODEC_FLAG_QSCALE as i32;
                    (*ctx).global_quality = i32::from(qp) * ff::ffi::FF_QP2LAMBDA;
                } else {
                    let bps = i64::from(bitrate) * 1000;
                    (*ctx).rc_max_rate = bps;
                    (*ctx).rc_buffer_size = (bps / 4).clamp(32_768, i32::MAX as i64) as i32;
                }
            } else if is_nvenc_encoder(name) {
                let (nv_preset, nv_multipass, nv_aq) = match opts.quality {
                    EncodeQuality::Fast => ("p1", "disabled", "0"),
                    // Match Sunshine's default: quarter-res two-pass for full bitrate accuracy &
                    // motion vectors without extra CUDA-core AQ contention (opt-in via --quality high).
                    EncodeQuality::Balanced => (
                        if vcodec == VideoCodec::H264 { "p2" } else { "p1" },
                        "qres",
                        "0",
                    ),
                    EncodeQuality::High => ("p4", "qres", "1"),
                };
                options.set("preset", nv_preset);
                options.set("tune", "ull");
                options.set("delay", "0");
                options.set("surfaces", "1");
                options.set("zerolatency", "1");
                options.set("rc-lookahead", "0");
                options.set("forced-idr", "1");
                options.set("spatial-aq", nv_aq);
                options.set("multipass", nv_multipass);
                options.set("b_ref_mode", "disabled");
                // Constrained VBR (capped by rc_max_rate + rc_buffer_size) avoids CBR wasting
                // bits on static screens and refines 4K text scene cuts dramatically faster
                // (+4..8 dB on frame+1, ~40-50 dB within 0.5 s) with zero added latency.
                options.set("rc", if qp.is_some() { "constqp" } else { "vbr" });
                if vcodec != VideoCodec::Av1 {
                    options.set("dpb_size", "4");
                    if opts.intra_refresh {
                        options.set("intra-refresh", "1");
                        options.set("single-slice-intra-refresh", "1");
                    }
                } else {
                    options.set("ldkfs", "1");
                }
                if vcodec == VideoCodec::Hevc {
                    if opts.yuv444 {
                        options.set("profile", "rext");
                    } else if opts.bit10 || opts.hdr {
                        options.set("profile", "main10");
                    }
                } else if vcodec == VideoCodec::H264 {
                    options.set("profile", if opts.yuv444 { "high444p" } else { "high" });
                }
                if qp.is_none() {
                    let bps = i64::from(bitrate) * 1000;
                    (*ctx).rc_max_rate = bps;
                    let vbv = nvenc_vbv_bits(bps, fps, opts.quality);
                    (*ctx).rc_buffer_size = vbv;
                    (*ctx).rc_initial_buffer_occupancy = vbv;
                }
                let mut device = ptr::null_mut();
                if ff::ffi::av_hwdevice_ctx_create(
                    &mut device,
                    ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
                    ptr::null(),
                    ptr::null_mut(),
                    AV_CUDA_USE_PRIMARY_CONTEXT,
                ) >= 0
                {
                    let pool = FramePool::new(
                        device,
                        Pixel::CUDA,
                        width,
                        height,
                        surface_format.sw_pixel(),
                        6,
                    )?;
                    encoder.set_format(Pixel::CUDA);
                    (*ctx).hw_device_ctx = device;
                    (*ctx).hw_frames_ctx = ff::ffi::av_buffer_ref(pool.0);
                    ensure!(!(*ctx).hw_frames_ctx.is_null(), "cannot ref CUDA frame pool");
                    #[cfg(unix)]
                    if std::env::var("IROH_VIEW_GPU_CONVERT").as_deref() != Ok("0") {
                        match CudaGlConverter::new(
                            device,
                            width,
                            height,
                            surface_format,
                            opts.hdr,
                            prefer_x11_glx,
                        ) {
                            Ok(gl_conv) => {
                                converter = Some(GpuConverter::Cuda {
                                    converter: gl_conv,
                                    nv12_pool: pool,
                                });
                            }
                            Err(e) => {
                                eprintln!("NVIDIA CUDA-GL conversion unavailable: {e:#}");
                                cuda_pool = Some(pool);
                            }
                        }
                    } else {
                        cuda_pool = Some(pool);
                    }
                    #[cfg(windows)]
                    {
                        cuda_pool = Some(pool);
                    }
                } else {
                    encoder.set_format(Pixel::BGRA);
                }
            } else {
                encoder.set_format(target_sw_pixel);
                // Slice threading keeps 0-frame latency while scaling software fallback across cores.
                (*ctx).thread_type = ff::ffi::FF_THREAD_SLICE as i32;
                (*ctx).thread_count = std::thread::available_parallelism()
                    .map(|n| n.get().min(8) as i32)
                    .unwrap_or(1);
                let x264_preset = match opts.quality {
                    EncodeQuality::Fast => "ultrafast",
                    EncodeQuality::Balanced => "superfast",
                    EncodeQuality::High => "veryfast",
                };
                options.set("preset", x264_preset);
                options.set("tune", "zerolatency");
                let x264_params = if opts.intra_refresh {
                    "repeat-headers=1:scenecut=0:sync-lookahead=0:sliced-threads=1:intra-refresh=1"
                } else {
                    "repeat-headers=1:scenecut=0:sync-lookahead=0:sliced-threads=1"
                };
                options.set("x264-params", x264_params);
                if qp.is_none() {
                    let bps = i64::from(bitrate) * 1000;
                    (*ctx).rc_max_rate = bps;
                    (*ctx).rc_buffer_size = x264_vbv_bits(bps, fps);
                }
            }
        }
        if let Some(qp) = qp
            && !is_qsv_encoder(name)
            && !is_amf_encoder(name)
            && !is_mf_encoder(name)
        {
            options.set("qp", &qp.to_string());
        }
        let encoder = encoder.open_with(options)?;
        let scaler = if is_nvenc_encoder(name) && encoder.format() == Pixel::BGRA {
            None
        } else {
            let mut s = Scaler::get(
                Pixel::BGRA,
                width,
                height,
                target_sw_pixel,
                width,
                height,
                Flags::BILINEAR,
            )?;
            unsafe {
                let cs = ff::ffi::sws_getCoefficients(ff::ffi::SWS_CS_ITU709 as i32);
                ff::ffi::sws_setColorspaceDetails(
                    s.as_mut_ptr(),
                    cs,
                    1, // full-range RGB input
                    cs,
                    0, // limited-range BT.709 YUV output
                    0,
                    1 << 16,
                    1 << 16,
                );
            }
            Some(s)
        };
        let encoder_format = encoder.format();
        let preparer = Preparer {
            name: name.into(),
            encoder_format,
            hdr: opts.hdr,
            converter,
            cuda_pool,
            vaapi_upload_pool,
            qsv_frames_pool,
            scaler,
            sequence: 0,
        };
        Ok(Self {
            name: name.into(),
            qp,
            low_power,
            bitrate,
            fps,
            quality: opts.quality,
            encoder,
            preparer: Some(preparer),
            capture_leases: VecDeque::new(),
            sequence: 0,
            color_convert: Default::default(),
            hw_upload: Default::default(),
            hw_import: Default::default(),
            submit: Default::default(),
            receive: Default::default(),
            frame_bytes: Default::default(),
            encoded_qp: Default::default(),
            keyframes: 0,
            last_packet_bytes: 0,
            last_packet_qp: None,
        })
    }

    /// Configured rate-control VBV buffer size in bytes (0 when in CQP / uncapped mode).
    pub fn vbv_bytes(&self) -> u32 {
        unsafe {
            let bits = (*self.encoder.as_ptr()).rc_buffer_size;
            if bits > 0 { (bits as u32) / 8 } else { 0 }
        }
    }

    /// Returns true when the active FFmpeg encoder supports live in-place bitrate updates via
    /// `AVCodecContext` (`bit_rate` / `rc_max_rate` / `rc_buffer_size`) without closing and
    /// reopening the encoder or forcing a fresh IDR keyframe.
    pub fn supports_live_bitrate(&self) -> bool {
        self.qp.is_none() && (is_nvenc_encoder(&self.name) || self.name == "libx264")
    }

    /// Update the encoder's target bitrate (in kbit/s) in-place when supported. Returns `true`
    /// if the bitrate was applied live without recreating the encoder.
    pub fn set_bitrate(&mut self, bitrate: u32) -> bool {
        if !self.supports_live_bitrate() {
            return false;
        }
        if bitrate == self.bitrate {
            return true;
        }
        let bps = i64::from(bitrate) * 1000;
        unsafe {
            let ctx = self.encoder.as_mut_ptr();
            (*ctx).bit_rate = bps;
            (*ctx).rc_max_rate = bps;
            if is_nvenc_encoder(&self.name) {
                let vbv = nvenc_vbv_bits(bps, self.fps, self.quality);
                (*ctx).rc_buffer_size = vbv;
                (*ctx).rc_initial_buffer_occupancy = vbv;
            } else {
                (*ctx).rc_buffer_size = x264_vbv_bits(bps, self.fps);
            }
        }
        self.bitrate = bitrate;
        true
    }

    #[cfg(test)]
    pub fn gpu_conversion(&self) -> bool {
        self.preparer.as_ref().is_some_and(Preparer::gpu_conversion)
    }

    pub fn take_preparer(&mut self) -> Option<Preparer> {
        self.preparer.take()
    }

    pub fn encode_prepared(
        &mut self,
        prepared: PreparedFrame,
        force_key: bool,
    ) -> Result<Vec<(bool, Vec<u8>)>> {
        let PreparedFrame {
            mut frame,
            lease,
            import_dur,
            convert_dur,
            upload_dur,
        } = prepared;
        if let Some(dur) = import_dur {
            self.hw_import.record(dur);
        }
        if let Some(dur) = convert_dur {
            self.color_convert.record(dur);
        }
        if let Some(dur) = upload_dur {
            self.hw_upload.record(dur);
        }
        let current_pts = self.sequence;
        frame.set_pts(Some(current_pts));
        self.sequence += 1;
        frame.set_kind(if force_key {
            ff::picture::Type::I
        } else {
            ff::picture::Type::None
        });
        if let Some(lease) = lease {
            self.capture_leases.push_back((current_pts, lease));
        }
        let start = std::time::Instant::now();
        let send_res = self.encoder.send_frame(&frame);
        self.submit.record(start.elapsed());
        if let Err(e) = send_res {
            self.capture_leases.clear();
            return Err(e.into());
        }
        let start = std::time::Instant::now();
        let mut out = Vec::new();
        let mut packet = ff::Packet::empty();
        loop {
            match self.encoder.receive_packet(&mut packet) {
                Ok(()) => {
                    let is_key = packet.is_key();
                    let data = packet.data().unwrap_or_default().to_vec();
                    let qp = packet_qp(&packet);
                    if is_key {
                        self.keyframes = self.keyframes.saturating_add(1);
                    }
                    self.frame_bytes.record(data.len() as f64);
                    self.last_packet_bytes = data.len();
                    self.last_packet_qp = qp;
                    if let Some(qp) = qp {
                        self.encoded_qp.record(qp);
                    }
                    out.push((is_key, data));
                    if let Some(pts) = packet.pts() {
                        while self
                            .capture_leases
                            .front()
                            .is_some_and(|(lease_pts, _)| *lease_pts <= pts)
                        {
                            self.capture_leases.pop_front();
                        }
                    }
                }
                Err(ref e) if is_eagain(e) => break,
                Err(e) => {
                    self.capture_leases.clear();
                    return Err(e.into());
                }
            }
        }
        while self.capture_leases.len() > 2 {
            self.capture_leases.pop_front();
        }
        self.receive.record(start.elapsed());
        Ok(out)
    }

    /// Single-threaded convenience wrapper used by tests.
    #[cfg(test)]
    pub fn encode(
        &mut self,
        input: frame::Video,
        force_key: bool,
    ) -> Result<Vec<(bool, Vec<u8>)>> {
        let prepared = self
            .preparer
            .as_mut()
            .context("encoder preparer was split out")?
            .prepare_cpu(input)?;
        self.encode_prepared(prepared, force_key)
    }
}

unsafe extern "C" fn decode_format(
    ctx: *mut ff::ffi::AVCodecContext,
    formats: *const ff::ffi::AVPixelFormat,
) -> ff::ffi::AVPixelFormat {
    unsafe {
        let preferred = if !ctx.is_null() && !(*ctx).hw_device_ctx.is_null() {
            let dev = (*(*ctx).hw_device_ctx)
                .data
                .cast::<ff::ffi::AVHWDeviceContext>();
            match (*dev).type_ {
                ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA => {
                    Some(ff::ffi::AVPixelFormat::AV_PIX_FMT_CUDA)
                }
                ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI => {
                    Some(ff::ffi::AVPixelFormat::AV_PIX_FMT_VAAPI)
                }
                ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA => {
                    Some(ff::ffi::AVPixelFormat::AV_PIX_FMT_D3D11)
                }
                _ => None,
            }
        } else {
            None
        };
        if let Some(want) = preferred {
            let mut p = formats;
            while *p != ff::ffi::AVPixelFormat::AV_PIX_FMT_NONE {
                if *p == want {
                    return *p;
                }
                p = p.add(1);
            }
        }
        // FFmpeg can fall back to its software format when hardware rejects a stream.
        let mut p = formats;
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

fn static_decoder_name(codec: VideoCodec, format: Pixel) -> &'static str {
    match (codec, format) {
        (VideoCodec::H264, Pixel::VAAPI) => "H264 VAAPI",
        (VideoCodec::H264, Pixel::CUDA) => "H264 CUDA",
        (VideoCodec::H264, Pixel::D3D11) => "H264 D3D11VA",
        (VideoCodec::H264, _) => "H264 software",
        (VideoCodec::Hevc, Pixel::VAAPI) => "HEVC VAAPI",
        (VideoCodec::Hevc, Pixel::CUDA) => "HEVC CUDA",
        (VideoCodec::Hevc, Pixel::D3D11) => "HEVC D3D11VA",
        (VideoCodec::Hevc, _) => "HEVC software",
        (VideoCodec::Av1, Pixel::VAAPI) => "AV1 VAAPI",
        (VideoCodec::Av1, Pixel::CUDA) => "AV1 CUDA",
        (VideoCodec::Av1, Pixel::D3D11) => "AV1 D3D11VA",
        (VideoCodec::Av1, _) => "AV1 software",
    }
}

pub struct Decoder {
    pub name: &'static str,
    pub codec: VideoCodec,
    decoder: ff::decoder::Video,
    packet: ff::Packet,
    #[cfg(test)]
    rgba_scaler: Option<Scaler>,
    #[cfg(test)]
    rgba_shape: (Pixel, u32, u32),
}

impl Decoder {
    pub fn new_with(video_codec: VideoCodec, preference: DecodePreference) -> Result<Self> {
        // FFmpeg's default `find(AV1)` resolves to software-only `libdav1d`, which does not
        // support VAAPI/CUDA hwaccel; use the native `av1` decoder for hardware acceleration.
        let codec = if video_codec == VideoCodec::Av1 && preference != DecodePreference::Software {
            ff::decoder::find_by_name("av1").or_else(|| ff::decoder::find(video_codec.id()))
        } else {
            ff::decoder::find(video_codec.id())
        }
        .with_context(|| format!("{} decoder missing", video_codec.label()))?;
        let mut context = codec::context::Context::new_with_codec(codec);
        let mut hw_attached = false;
        unsafe {
            let ctx = context.as_mut_ptr();
            (*ctx).flags |= (ff::ffi::AV_CODEC_FLAG_LOW_DELAY
                | ff::ffi::AV_CODEC_FLAG_OUTPUT_CORRUPT) as i32;
            (*ctx).flags2 |= ff::ffi::AV_CODEC_FLAG2_SHOW_ALL;

            let try_cuda = |ctx: *mut ff::ffi::AVCodecContext| -> bool {
                let mut device = ptr::null_mut();
                if ff::ffi::av_hwdevice_ctx_create(
                    &mut device,
                    ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
                    ptr::null(),
                    ptr::null_mut(),
                    AV_CUDA_USE_PRIMARY_CONTEXT,
                ) >= 0
                {
                    (*ctx).hw_device_ctx = device;
                    (*ctx).get_format = Some(decode_format);
                    (*ctx).extra_hw_frames = 5;
                    (*ctx).thread_count = 1;
                    true
                } else {
                    false
                }
            };

            #[cfg(windows)]
            let try_d3d11va = |ctx: *mut ff::ffi::AVCodecContext| -> bool {
                let mut device = ptr::null_mut();
                if ff::ffi::av_hwdevice_ctx_create(
                    &mut device,
                    ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
                    ptr::null(),
                    ptr::null_mut(),
                    0,
                ) >= 0
                {
                    (*ctx).hw_device_ctx = device;
                    (*ctx).get_format = Some(decode_format);
                    (*ctx).extra_hw_frames = 5;
                    (*ctx).thread_count = 1;
                    true
                } else {
                    false
                }
            };

            #[cfg(unix)]
            let try_vaapi = |ctx: *mut ff::ffi::AVCodecContext| -> bool {
                let devices = vaapi::discover_devices();
                let discovered = !devices.is_empty();
                let mut paths: Vec<Option<String>> = devices
                    .into_iter()
                    .filter(|d| vaapi::supports_decode(&d.path, video_codec))
                    .map(|d| Some(d.path))
                    .collect();
                if paths.is_empty() && !discovered {
                    paths.push(None);
                }
                for path in paths {
                    let c_path = path.as_deref().and_then(|s| CString::new(s).ok());
                    let _xext = if c_path.is_none() {
                        let _ = crate::x11::init();
                        Some(crate::x11::lock_xext())
                    } else {
                        None
                    };
                    let mut device = ptr::null_mut();
                    if ff::ffi::av_hwdevice_ctx_create(
                        &mut device,
                        ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                        c_path.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                        ptr::null_mut(),
                        0,
                    ) >= 0
                    {
                        (*ctx).hw_device_ctx = device;
                        (*ctx).get_format = Some(decode_format);
                        (*ctx).extra_hw_frames = 5;
                        (*ctx).thread_count = 1;
                        return true;
                    }
                }
                false
            };

            #[cfg(unix)]
            match preference {
                DecodePreference::Cuda => {
                    hw_attached = try_cuda(ctx) || try_vaapi(ctx);
                }
                DecodePreference::Vaapi | DecodePreference::D3d11va | DecodePreference::Auto => {
                    hw_attached = try_vaapi(ctx) || try_cuda(ctx);
                }
                DecodePreference::Software => (),
            }

            #[cfg(windows)]
            match preference {
                DecodePreference::Cuda => {
                    hw_attached = try_cuda(ctx) || try_d3d11va(ctx);
                }
                DecodePreference::D3d11va | DecodePreference::Vaapi | DecodePreference::Auto => {
                    hw_attached = try_d3d11va(ctx) || try_cuda(ctx);
                }
                DecodePreference::Software => (),
            }

            if !hw_attached {
                // Software fallback: slice threading preserves 0-frame reordering latency.
                (*ctx).thread_type = ff::ffi::FF_THREAD_SLICE as i32;
                (*ctx).thread_count = std::thread::available_parallelism()
                    .map(|n| n.get().min(4) as i32)
                    .unwrap_or(1);
            }
        }
        Ok(Self {
            name: static_decoder_name(video_codec, Pixel::None),
            codec: video_codec,
            decoder: context.decoder().video()?,
            packet: ff::Packet::empty(),
            #[cfg(test)]
            rgba_scaler: None,
            #[cfg(test)]
            rgba_shape: (Pixel::None, 0, 0),
        })
    }

    pub fn decode(&mut self, bytes: &[u8]) -> Result<Option<frame::Video>> {
        use ff::packet::Mut as _;
        // Reuse the AVPacket's refcounted AVBuffer when writable and large enough to eliminate
        // 60 Hz av_malloc/av_free churn on steady-state video frames.
        let needed = bytes.len() + ff::ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize;
        unsafe {
            let pkt = self.packet.as_mut_ptr();
            let reusable = !(*pkt).buf.is_null()
                && ff::ffi::av_buffer_is_writable((*pkt).buf) != 0
                && (*(*pkt).buf).size >= needed;
            if reusable {
                let dst = (*(*pkt).buf).data;
                ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
                ptr::write_bytes(
                    dst.add(bytes.len()),
                    0,
                    ff::ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize,
                );
                (*pkt).data = dst;
                (*pkt).size = bytes.len() as i32;
                (*pkt).pts = ff::ffi::AV_NOPTS_VALUE;
                (*pkt).dts = ff::ffi::AV_NOPTS_VALUE;
                (*pkt).flags = 0;
            } else {
                ff::ffi::av_packet_unref(pkt);
                av_result(ff::ffi::av_new_packet(pkt, bytes.len() as i32))?;
                ptr::copy_nonoverlapping(bytes.as_ptr(), (*pkt).data, bytes.len());
            }
        }
        self.decoder.send_packet(&self.packet)?;
        let mut latest = None;
        loop {
            let mut frame = frame::Video::empty();
            match self.decoder.receive_frame(&mut frame) {
                Ok(()) => {
                    self.name = static_decoder_name(self.codec, frame.format());
                    ensure!(
                        u64::from(frame.width()) * u64::from(frame.height()) <= 33_177_600,
                        "decoded frame too large"
                    );
                    latest = Some(frame);
                }
                Err(ref e) if is_eagain(e) => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(latest)
    }

    #[cfg(test)]
    pub fn rgba(&mut self, input: &frame::Video) -> Result<frame::Video> {
        let mut downloaded = frame::Video::empty();
        let input = if matches!(
            input.format(),
            Pixel::VAAPI | Pixel::CUDA | Pixel::D3D11 | Pixel::DXVA2_VLD
        ) {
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
        if self.rgba_shape != shape {
            self.rgba_scaler = Some(Scaler::get(
                shape.0,
                shape.1,
                shape.2,
                Pixel::RGBA,
                shape.1,
                shape.2,
                Flags::BILINEAR,
            )?);
            self.rgba_shape = shape;
        }
        let scaler = self.rgba_scaler.as_mut().unwrap();
        unsafe {
            let spc = (*input.as_ptr()).colorspace;
            let cs_id = match spc {
                ff::ffi::AVColorSpace::AVCOL_SPC_BT2020_NCL
                | ff::ffi::AVColorSpace::AVCOL_SPC_BT2020_CL => ff::ffi::SWS_CS_BT2020 as i32,
                ff::ffi::AVColorSpace::AVCOL_SPC_SMPTE170M
                | ff::ffi::AVColorSpace::AVCOL_SPC_BT470BG => ff::ffi::SWS_CS_ITU601 as i32,
                _ => ff::ffi::SWS_CS_ITU709 as i32,
            };
            let full =
                i32::from((*input.as_ptr()).color_range == ff::ffi::AVColorRange::AVCOL_RANGE_JPEG);
            let cs = ff::ffi::sws_getCoefficients(cs_id);
            ff::ffi::sws_setColorspaceDetails(
                scaler.as_mut_ptr(),
                cs,
                full,
                cs,
                1,
                0,
                1 << 16,
                1 << 16,
            );
        }
        let mut rgba = frame::Video::empty();
        scaler.run(input, &mut rgba)?;
        Ok(rgba)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn vaapi_rate_control_policy_matches_intel_and_amd_capabilities() {
        // Intel with HuC (LP supports VBR + CBR): prefers LP + VBR first, then LP + CBR.
        let intel_huc = vaapi::EncodeCaps {
            entrypoint_normal: true,
            entrypoint_low_power: true,
            lp_vbr: true,
            lp_cbr: true,
            lp_cqp: true,
            normal_vbr: true,
            normal_cbr: true,
            normal_cqp: true,
            max_slices: 8,
            quality_range: 7,
        };
        assert_eq!(
            vaapi_attempts(VaapiVendor::Intel, VideoCodec::H264, intel_huc, None),
            vec![(true, "VBR"), (true, "CBR"), (false, "VBR"), (false, "CBR")]
        );
        assert_eq!(
            vaapi_attempts(VaapiVendor::Intel, VideoCodec::H264, intel_huc, Some(28)),
            vec![(true, "CQP"), (false, "CQP")]
        );

        // Intel without HuC (LP only supports CQP): bitrate mode falls back to normal VBR/CBR,
        // while --qp still unlocks LP CQP.
        let intel_no_huc = vaapi::EncodeCaps {
            entrypoint_normal: true,
            entrypoint_low_power: true,
            lp_vbr: false,
            lp_cbr: false,
            lp_cqp: true,
            normal_vbr: true,
            normal_cbr: true,
            normal_cqp: true,
            max_slices: 8,
            quality_range: 7,
        };
        assert_eq!(
            vaapi_attempts(VaapiVendor::Intel, VideoCodec::H264, intel_no_huc, None),
            vec![(false, "VBR"), (false, "CBR")]
        );
        assert_eq!(
            vaapi_attempts(VaapiVendor::Intel, VideoCodec::H264, intel_no_huc, Some(28)),
            vec![(true, "CQP"), (false, "CQP")]
        );

        // AMD VCN: always normal entrypoint, prefers CBR (1-second VBV) for H.264/HEVC,
        // and VBR (1-frame VBV) for AV1 (matching Sunshine's radeonsi AV1 whitelist).
        let amd = vaapi::EncodeCaps {
            entrypoint_normal: true,
            entrypoint_low_power: false,
            lp_vbr: false,
            lp_cbr: false,
            lp_cqp: false,
            normal_vbr: true,
            normal_cbr: true,
            normal_cqp: true,
            max_slices: 4,
            quality_range: 0,
        };
        assert_eq!(
            vaapi_attempts(VaapiVendor::Amd, VideoCodec::H264, amd, None),
            vec![(false, "CBR"), (false, "VBR")]
        );
        assert_eq!(
            vaapi_attempts(VaapiVendor::Amd, VideoCodec::Av1, amd, None),
            vec![(false, "VBR"), (false, "CBR")]
        );
        assert_eq!(
            vaapi_attempts(VaapiVendor::Amd, VideoCodec::H264, amd, Some(28)),
            vec![(false, "CQP")]
        );
    }

    #[test]
    fn decode_preference_matches_gpu_renderer_vendor() {
        assert_eq!(
            DecodePreference::from_renderer("NVIDIA GeForce RTX 3060 Laptop GPU/PCIe/SSE2"),
            DecodePreference::Cuda
        );
        assert_eq!(
            DecodePreference::from_renderer("Quadro T1000 with Max-Q Design"),
            DecodePreference::Cuda
        );
        #[cfg(target_os = "windows")]
        let expected_non_nv = DecodePreference::D3d11va;
        #[cfg(not(target_os = "windows"))]
        let expected_non_nv = DecodePreference::Vaapi;
        assert_eq!(
            DecodePreference::from_renderer("Mesa Intel(R) UHD Graphics (CML GT2)"),
            expected_non_nv
        );
        assert_eq!(
            DecodePreference::from_renderer("AMD Radeon Graphics (radeonsi, renoir)"),
            expected_non_nv
        );
        assert_eq!(VideoCodec::from_encoder_name("hevc_nvenc"), VideoCodec::Hevc);
        assert_eq!(VideoCodec::from_encoder_name("hevc_amf"), VideoCodec::Hevc);
        assert_eq!(VideoCodec::from_encoder_name("hevc_mf"), VideoCodec::Hevc);
        assert_eq!(VideoCodec::from_encoder_name("h264_mf"), VideoCodec::H264);
        assert_eq!(VideoCodec::from_encoder_name("av1_amf"), VideoCodec::Av1);
        assert_eq!(VideoCodec::from_encoder_name("hevc_vaapi"), VideoCodec::Hevc);
        assert_eq!(VideoCodec::from_encoder_name("h264_vaapi"), VideoCodec::H264);
        assert_eq!(VideoCodec::from_encoder_name("av1_vaapi"), VideoCodec::Av1);
        assert_eq!(VideoCodec::from_encoder_name("av1_nvenc"), VideoCodec::Av1);
        assert_eq!(VideoCodec::from_encoder_name("av1"), VideoCodec::Av1);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires NVIDIA NVENC/NVDEC GPU"]
    fn nvenc_10bit_p010_and_yuv444_round_trip() {
        ff::init().unwrap();
        let (w, h) = (256u32, 160u32);
        // 10-bit P010 HEVC + intra-refresh
        for opts in [
            EncodeOptions {
                bit10: true,
                hdr: false,
                yuv444: false,
                intra_refresh: true,
                quality: EncodeQuality::Balanced,
            },
            EncodeOptions {
                bit10: false,
                hdr: false,
                yuv444: true,
                intra_refresh: false,
                quality: EncodeQuality::Balanced,
            },
        ] {
            let mut encoder =
                Encoder::new_with_options(w, h, 60, 4000, "hevc_nvenc", None, opts).unwrap();
            assert!(encoder.gpu_conversion(), "hevc_nvenc {opts:?} lost GPU conversion");
            let mut decoder = Decoder::new_with(VideoCodec::Hevc, DecodePreference::Cuda).unwrap();
            for i in 0..4 {
                let mut frame = frame::Video::new(Pixel::BGRA, w, h);
                let stride = frame.stride(0);
                for row in 0..h as usize {
                    let color = if row < (h / 2) as usize {
                        [20u8, 40, 210, 255]
                    } else {
                        [210u8, 100, 20, 255]
                    };
                    let row_slice =
                        &mut frame.data_mut(0)[row * stride..row * stride + w as usize * 4];
                    for p in row_slice.as_chunks_mut::<4>().0 {
                        p.copy_from_slice(&color);
                    }
                }
                let packets = encoder.encode(frame, i == 0).unwrap();
                assert_eq!(packets.len(), 1);
                let decoded = decoder.decode(&packets[0].1).unwrap().unwrap();
                assert!(decoder.name.contains("CUDA"), "got {}", decoder.name);
                let (_, _, fmt) = unsafe { crate::cuda::frame_cuda_info(&decoded).unwrap() };
                if opts.bit10 {
                    assert_eq!(fmt, crate::cuda::SurfaceFormat::P010);
                } else if opts.yuv444 {
                    assert_eq!(fmt, crate::cuda::SurfaceFormat::Yuv444p);
                }
                let rgba = decoder.rgba(&decoded).unwrap();
                let dstride = rgba.stride(0);
                let top = &rgba.data(0)[16 * dstride + 16 * 4..16 * dstride + 16 * 4 + 4];
                assert!(
                    (top[0] as i32 - 210).abs() < 25
                        && (top[1] as i32 - 40).abs() < 25
                        && (top[2] as i32 - 20).abs() < 25,
                    "hevc_nvenc {opts:?} top mismatch: {top:?}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires AMD/Intel VAAPI 10-bit HEVC GPU"]
    fn vaapi_10bit_p010_round_trip() {
        ff::init().unwrap();
        let (w, h) = (256u32, 160u32);
        let opts = EncodeOptions {
            bit10: true,
            hdr: false,
            yuv444: false,
            intra_refresh: false,
            quality: EncodeQuality::Balanced,
        };
        let mut encoder =
            Encoder::new_with_options(w, h, 60, 4000, "hevc_vaapi", None, opts).unwrap();
        assert!(encoder.gpu_conversion(), "hevc_vaapi 10-bit lost GPU conversion");
        let mut decoder = Decoder::new_with(VideoCodec::Hevc, DecodePreference::Vaapi).unwrap();
        for i in 0..4 {
            let mut frame = frame::Video::new(Pixel::BGRA, w, h);
            let stride = frame.stride(0);
            for row in 0..h as usize {
                let color = if row < (h / 2) as usize {
                    [20u8, 40, 210, 255]
                } else {
                    [210u8, 100, 20, 255]
                };
                let row_slice =
                    &mut frame.data_mut(0)[row * stride..row * stride + w as usize * 4];
                for p in row_slice.as_chunks_mut::<4>().0 {
                    p.copy_from_slice(&color);
                }
            }
            let packets = encoder.encode(frame, i == 0).unwrap();
            assert_eq!(packets.len(), 1);
            let decoded = decoder.decode(&packets[0].1).unwrap().unwrap();
            assert!(decoder.name.contains("VAAPI"), "got {}", decoder.name);
            let rgba = decoder.rgba(&decoded).unwrap();
            let dstride = rgba.stride(0);
            let top = &rgba.data(0)[16 * dstride + 16 * 4..16 * dstride + 16 * 4 + 4];
            assert!(
                (top[0] as i32 - 210).abs() < 25
                    && (top[1] as i32 - 40).abs() < 25
                    && (top[2] as i32 - 20).abs() < 25,
                "hevc_vaapi 10-bit top mismatch: {top:?}"
            );
        }
    }

    #[test]
    fn auto_encoder_prefers_hevc_or_av1_above_4096px() {
        let opts = EncodeOptions::default();
        assert_eq!(
            auto_candidates(3840, 2160, true, opts),
            vec!["h264_nvenc", "h264_vaapi", "libx264"]
        );
        assert_eq!(
            auto_candidates(7680, 2160, true, opts),
            vec!["hevc_nvenc", "av1_nvenc", "hevc_vaapi", "av1_vaapi", "libx264"]
        );
        assert_eq!(
            auto_candidates(7680, 2160, false, opts),
            vec!["hevc_vaapi", "av1_vaapi", "hevc_nvenc", "av1_nvenc", "libx264"]
        );
    }

    #[test]
    fn ultrawide_7680x2160_software_encode_and_decode_round_trip() {
        ff::init().unwrap();
        let (w, h) = (7680u32, 2160u32);
        let mut encoder = Encoder::new(w, h, 60, 12_000, "libx264", None).unwrap();
        let mut decoder = Decoder::new_with(VideoCodec::H264, DecodePreference::Auto).unwrap();
        let mut frame = frame::Video::new(Pixel::BGRA, w, h);
        let stride = frame.stride(0);
        for row in 0..h as usize {
            let color = if row < (h / 2) as usize {
                [20u8, 40, 210, 255]
            } else {
                [210u8, 100, 20, 255]
            };
            let row_slice = &mut frame.data_mut(0)[row * stride..row * stride + w as usize * 4];
            for p in row_slice.as_chunks_mut::<4>().0 {
                p.copy_from_slice(&color);
            }
        }
        let packets = encoder.encode(frame, true).unwrap();
        assert_eq!(packets.len(), 1);
        assert!(packets[0].0, "first 7680x2160 packet must be a keyframe");
        let decoded = decoder.decode(&packets[0].1).unwrap().unwrap();
        assert_eq!((decoded.width(), decoded.height()), (w, h));
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU with HEVC NVENC/NVDEC"]
    fn ultrawide_7680x2160_auto_uses_hevc_hardware() {
        ff::init().unwrap();
        let (w, h) = (7680u32, 2160u32);
        let mut encoder = Encoder::new_with_options(
            w,
            h,
            60,
            12_000,
            "auto",
            None,
            EncodeOptions::default(),
        )
        .unwrap();
        assert!(
            encoder.name == "hevc_nvenc"
                || encoder.name == "hevc_vaapi"
                || encoder.name == "av1_nvenc"
                || encoder.name == "av1_vaapi",
            "expected HEVC/AV1 hardware encoder for 7680x2160, got {}",
            encoder.name
        );
        let vcodec = VideoCodec::from_encoder_name(&encoder.name);
        let mut decoder = Decoder::new_with(vcodec, DecodePreference::Cuda).unwrap();
        let mut frame = frame::Video::new(Pixel::BGRA, w, h);
        let stride = frame.stride(0);
        for row in 0..h as usize {
            let color = if row < (h / 2) as usize {
                [20u8, 40, 210, 255]
            } else {
                [210u8, 100, 20, 255]
            };
            let row_slice = &mut frame.data_mut(0)[row * stride..row * stride + w as usize * 4];
            for p in row_slice.as_chunks_mut::<4>().0 {
                p.copy_from_slice(&color);
            }
        }
        let packets = encoder.encode(frame, true).unwrap();
        assert_eq!(packets.len(), 1);
        assert!(packets[0].0);
        let decoded = decoder.decode(&packets[0].1).unwrap().unwrap();
        assert_eq!((decoded.width(), decoded.height()), (w, h));
        assert!(decoder.name.contains("CUDA"), "got {}", decoder.name);
    }

    #[test]
    fn software_codec_modes_reconfigure_and_force_keyframes() {
        codec_modes_reconfigure_and_force_keyframes("libx264", DecodePreference::Auto);
    }
    #[test]
    fn software_live_bitrate_updates_without_recreating_encoder() {
        live_bitrate_updates_without_recreating_encoder("libx264", DecodePreference::Auto);
    }
    #[test]
    #[ignore = "requires an NVIDIA GPU with NVENC"]
    fn nvenc_emits_each_frame_without_delay() {
        codec_modes_reconfigure_and_force_keyframes("h264_nvenc", DecodePreference::Cuda);
        codec_modes_reconfigure_and_force_keyframes("hevc_nvenc", DecodePreference::Cuda);
    }
    #[test]
    #[ignore = "requires an NVIDIA GPU with NVENC"]
    fn nvenc_live_bitrate_updates_without_recreating_encoder() {
        live_bitrate_updates_without_recreating_encoder("h264_nvenc", DecodePreference::Cuda);
        live_bitrate_updates_without_recreating_encoder("hevc_nvenc", DecodePreference::Cuda);
    }
    #[test]
    #[ignore = "requires an Intel or AMD GPU with VAAPI"]
    fn vaapi_emits_each_frame_without_delay() {
        codec_modes_reconfigure_and_force_keyframes("h264_vaapi", DecodePreference::Vaapi);
        codec_modes_reconfigure_and_force_keyframes("hevc_vaapi", DecodePreference::Vaapi);
    }
    #[test]
    #[ignore = "requires Intel QSV runtime and VAAPI H264 encoding and decoding"]
    fn qsv_emits_each_frame_without_delay() {
        codec_modes_reconfigure_and_force_keyframes("h264_qsv", DecodePreference::Vaapi);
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
    fn codec_modes_reconfigure_and_force_keyframes(choice: &str, decode_pref: DecodePreference) {
        ff::init().unwrap();
        let video_codec = VideoCodec::from_encoder_name(choice);
        // 256x160 satisfies Ampere/Ada NVENC and HEVC NVDEC minimum dimensions (>= 145x144).
        let (w, h) = (256u32, 160u32);
        for qp in [None, Some(28)] {
            let mut encoder = Encoder::new(w, h, 60, 2000, choice, qp).unwrap();
            let mut decoder = Decoder::new_with(video_codec, decode_pref).unwrap();
            for i in 0..5 {
                if i == 2 && qp.is_none() {
                    encoder = Encoder::new(w, h, 60, 1000, choice, None).unwrap();
                }
                let mut frame = frame::Video::new(Pixel::BGRA, w, h);
                let stride = frame.stride(0);
                // Top half red (BGRA: 20, 40, 210, 255), bottom half blue (BGRA: 210, 100, 20, 255)
                // to verify both color accuracy and vertical orientation across all GPU backends.
                for row in 0..h as usize {
                    let color = if row < (h / 2) as usize {
                        [20u8, 40, 210, 255]
                    } else {
                        [210u8, 100, 20, 255]
                    };
                    let row_slice = &mut frame.data_mut(0)[row * stride..row * stride + w as usize * 4];
                    for p in row_slice.as_chunks_mut::<4>().0 {
                        p.copy_from_slice(&color);
                    }
                }
                let packets = encoder.encode(frame, i == 3).unwrap();
                assert_eq!(packets.len(), 1, "{choice} qp={qp:?} frame={i}");
                if choice != "libx264" {
                    assert!(
                        encoder.gpu_conversion(),
                        "{choice} lost GPU conversion on frame {i}"
                    );
                }
                if i == 0 || i == 3 || (i == 2 && qp.is_none()) {
                    assert!(packets[0].0, "{choice} expected keyframe on frame {i}");
                }
                let decoded = decoder.decode(&packets[0].1).unwrap().unwrap();
                if decode_pref == DecodePreference::Cuda {
                    assert!(
                        decoder.name.contains("CUDA"),
                        "expected CUDA decode for {choice}, got {}",
                        decoder.name
                    );
                } else if decode_pref == DecodePreference::Vaapi {
                    assert!(
                        decoder.name.contains("VAAPI"),
                        "expected VAAPI decode for {choice}, got {}",
                        decoder.name
                    );
                }
                let decoded = decoder.rgba(&decoded).unwrap();
                assert_eq!((decoded.width(), decoded.height()), (w, h));
                let dstride = decoded.stride(0);
                let top = &decoded.data(0)[16 * dstride + 16 * 4..16 * dstride + 16 * 4 + 4];
                let bot = &decoded.data(0)[(h as usize - 16) * dstride + 16 * 4
                    ..(h as usize - 16) * dstride + 16 * 4 + 4];
                assert!(
                    (top[0] as i32 - 210).abs() < 20
                        && (top[1] as i32 - 40).abs() < 20
                        && (top[2] as i32 - 20).abs() < 20,
                    "{choice} top color/orientation mismatch: {top:?}"
                );
                assert!(
                    (bot[0] as i32 - 20).abs() < 20
                        && (bot[1] as i32 - 100).abs() < 20
                        && (bot[2] as i32 - 210).abs() < 20,
                    "{choice} bottom color/orientation mismatch: {bot:?}"
                );
            }
        }
    }

    fn live_bitrate_updates_without_recreating_encoder(choice: &str, decode_pref: DecodePreference) {
        ff::init().unwrap();
        let video_codec = VideoCodec::from_encoder_name(choice);
        let (w, h) = (640u32, 360u32);
        let mut encoder = Encoder::new(w, h, 60, 6000, choice, None).unwrap();
        assert!(encoder.supports_live_bitrate(), "{choice} should support live bitrate");
        let mut decoder = Decoder::new_with(video_codec, decode_pref).unwrap();

        let make_frame = |tick: u32| -> frame::Video {
            let mut frame = frame::Video::new(Pixel::BGRA, w, h);
            let stride = frame.stride(0);
            // Scrolling high-detail pattern (compressible like real desktop text/UI, unlike white
            // noise which hits QP 51 floor before 500 kbit/s).
            let shift = (tick * 7) as usize;
            for row in 0..h as usize {
                let row_slice =
                    &mut frame.data_mut(0)[row * stride..row * stride + w as usize * 4];
                let y = row + shift;
                for (col, p) in row_slice.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let x = col + shift * 2;
                    let fg = (y % 12 < 5) && ((x / 3 + y / 5) % 7 < 4);
                    let color = if fg {
                        [
                            ((x * 5) & 0xff) as u8,
                            ((y * 7) & 0xff) as u8,
                            (((x ^ y) * 3) & 0xff) as u8,
                            255,
                        ]
                    } else {
                        [32, 40, 56, 255]
                    };
                    p.copy_from_slice(&color);
                }
            }
            frame
        };

        let mut high_bytes = 0usize;
        let mut low_bytes = 0usize;
        let mut recovered_bytes = 0usize;

        for i in 0..90u32 {
            if i == 30 {
                assert!(encoder.set_bitrate(500));
                assert_eq!(encoder.bitrate, 500);
            } else if i == 60 {
                assert!(encoder.set_bitrate(5000));
                assert_eq!(encoder.bitrate, 5000);
            }
            let packets = encoder.encode(make_frame(i), false).unwrap();
            assert_eq!(packets.len(), 1, "{choice} frame={i}");
            let (is_key, ref data) = packets[0];
            if i == 0 {
                assert!(is_key, "{choice} first frame must be a keyframe");
            } else if choice == "libx264" {
                assert!(
                    !is_key,
                    "{choice} live bitrate change must not force an IDR keyframe (frame={i})"
                );
            } else if i != 30 && i != 60 {
                // FFmpeg's nvenc `reconfig_encoder()` sets `forceIDR = 1` on the reconfigure frame
                // itself (30, 60) while keeping the NVENC session and CUDA pipeline alive in-place.
                assert!(
                    !is_key,
                    "{choice} unexpected keyframe outside bitrate reconfig (frame={i})"
                );
            }
            let decoded = decoder.decode(data).unwrap().unwrap();
            assert_eq!((decoded.width(), decoded.height()), (w, h));
            if (10..30).contains(&i) {
                high_bytes += data.len();
            } else if (40..60).contains(&i) {
                low_bytes += data.len();
            } else if (70..90).contains(&i) {
                recovered_bytes += data.len();
            }
        }

        assert!(
            low_bytes * 2 < high_bytes,
            "{choice} live bitrate cut did not reduce output size: high={high_bytes}B low={low_bytes}B"
        );
        assert!(
            recovered_bytes > low_bytes * 2,
            "{choice} live bitrate recovery did not increase output size: low={low_bytes}B recovered={recovered_bytes}B"
        );
    }

    /// Synthesize a realistic dense terminal text frame ("htop" vs "top") with 1-2 px glyphs on a
    /// dark background for scene-cut compression & refinement tests.
    fn make_terminal_bgra(w: u32, h: u32, seed: u32) -> frame::Video {
        let mut frame = frame::Video::new(Pixel::BGRA, w, h);
        let stride = frame.stride(0);
        let data = frame.data_mut(0);
        let cols = (w as usize / 10) * 7 / 10;
        for y in 0..h as usize {
            let row = &mut data[y * stride..y * stride + w as usize * 4];
            let cell_y = y / 20;
            let gy = y % 20;
            for x in 0..w as usize {
                let cell_x = x / 10;
                let gx = x % 10;
                let in_text = cell_x < cols && (cell_y % 2 == 0 || cell_y < 10);
                let hash = ((cell_x as u32)
                    .wrapping_mul(2654435761)
                    ^ (cell_y as u32).wrapping_mul(2246822519)
                    ^ seed.wrapping_mul(3266489917))
                    >> 16;
                let glyph_on = in_text
                    && (2..=7).contains(&gx)
                    && (4..=15).contains(&gy)
                    && (hash & 3) != 0
                    && (((hash >> ((gx + gy) & 15)) & 1) != 0);
                let px = if glyph_on {
                    if seed == 1 && cell_y < 6 {
                        [110, 230, 120, 255]
                    } else {
                        [225, 225, 225, 255]
                    }
                } else {
                    [18, 20, 24, 255]
                };
                row[x * 4..x * 4 + 4].copy_from_slice(&px);
            }
        }
        frame
    }

    fn text_scene_cut_refines(choice: &str, w: u32, h: u32, bitrate_kbps: u32) -> (f64, f64, Option<f64>) {
        ff::init().unwrap();
        let vcodec = VideoCodec::from_encoder_name(choice);
        let opts = EncodeOptions {
            quality: EncodeQuality::High,
            ..EncodeOptions::default()
        };
        let mut encoder =
            Encoder::new_with_options(w, h, 60, bitrate_kbps, choice, None, opts).unwrap();
        let mut decoder = Decoder::new_with(vcodec, DecodePreference::Software).unwrap();

        let bgra_htop = make_terminal_bgra(w, h, 1);
        let bgra_top = make_terminal_bgra(w, h, 2);
        let mut sws = Scaler::get(Pixel::BGRA, w, h, Pixel::NV12, w, h, Flags::BILINEAR).unwrap();
        unsafe {
            let cs = ff::ffi::sws_getCoefficients(ff::ffi::SWS_CS_ITU709 as i32);
            ff::ffi::sws_setColorspaceDetails(
                sws.as_mut_ptr(),
                cs,
                1,
                cs,
                0,
                0,
                1 << 16,
                1 << 16,
            );
        }
        let mut ref_top = frame::Video::new(Pixel::NV12, w, h);
        sws.run(&bgra_top, &mut ref_top).unwrap();
        let psnr_y = |dec: &frame::Video, target: &frame::Video| -> f64 {
            let ds = dec.stride(0);
            let dd = dec.data(0);
            let ts = target.stride(0);
            let td = target.data(0);
            let mut mse = 0.0f64;
            let mut count = 0usize;
            for y in (0..h as usize).step_by(2) {
                let drow = &dd[y * ds..y * ds + w as usize];
                let trow = &td[y * ts..y * ts + w as usize];
                for x in (0..w as usize).step_by(2) {
                    let diff = f64::from(drow[x]) - f64::from(trow[x]);
                    mse += diff * diff;
                    count += 1;
                }
            }
            mse /= count.max(1) as f64;
            if mse <= 1e-9 {
                99.0
            } else {
                10.0 * (255.0 * 255.0 / mse).log10()
            }
        };

        for i in 0..30 {
            let mut f = frame::Video::empty();
            unsafe {
                assert!(ff::ffi::av_frame_ref(f.as_mut_ptr(), bgra_htop.as_ptr()) >= 0);
            }
            let pkts = encoder.encode(f, i == 0).unwrap();
            let _ = decoder.decode(&pkts[0].1).unwrap();
        }
        let mut psnr_first = 0.0;
        let mut psnr_last = 0.0;
        for step in 0..30 {
            let mut f = frame::Video::empty();
            unsafe {
                assert!(ff::ffi::av_frame_ref(f.as_mut_ptr(), bgra_top.as_ptr()) >= 0);
            }
            let pkts = encoder.encode(f, false).unwrap();
            let dec = decoder.decode(&pkts[0].1).unwrap().unwrap();
            let p = psnr_y(&dec, &ref_top);
            if step == 0 {
                psnr_first = p;
            }
            psnr_last = p;
        }
        assert!(
            encoder.frame_bytes.summary().count >= 60,
            "{choice} should record frame_bytes observability"
        );
        assert!(
            encoder.encoded_qp.summary().count >= 60,
            "{choice} should record encoded_qp observability"
        );
        assert!(
            encoder.vbv_bytes() >= (bitrate_kbps * 1000 / 8) / 3,
            "{choice} VBV should give >= 333 ms burst headroom, got {}B",
            encoder.vbv_bytes()
        );
        eprintln!(
            "{choice} {w}x{h}@{bitrate_kbps}k: cut0={psnr_first:.2} dB -> cut29={psnr_last:.2} dB (last_qp={:?}, vbv={}KB)",
            encoder.last_packet_qp,
            encoder.vbv_bytes() / 1024
        );
        (psnr_first, psnr_last, encoder.last_packet_qp)
    }

    #[test]
    fn libx264_text_scene_cut_refines_cleanly() {
        let (first, last, last_qp) = text_scene_cut_refines("libx264", 1280, 720, 2_000);
        assert!(
            last > first + 6.0 && last >= 33.0,
            "libx264 30-frame refinement should sharpen text scene cut: first={first:.2} dB last={last:.2} dB qp={last_qp:?}"
        );
    }

    #[test]
    #[ignore = "requires an NVIDIA GPU with NVENC"]
    fn nvenc_4k_text_scene_cut_refines_cleanly() {
        for choice in ["h264_nvenc", "hevc_nvenc"] {
            let (first, last, last_qp) = text_scene_cut_refines(choice, 3840, 2160, 12_000);
            assert!(
                last > first + 8.0 && last >= 36.0,
                "{choice} 30-frame refinement should sharpen 4K text scene cut: first={first:.2} dB last={last:.2} dB qp={last_qp:?}"
            );
            assert!(
                last_qp.is_some_and(|q| q <= 24.0),
                "{choice} should converge to crisp QP <= 24 after 0.5 s static refinement, got {last_qp:?}"
            );
        }
    }
}
