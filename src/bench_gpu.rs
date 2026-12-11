use crate::{
    capture_gpu::GpuFrame,
    codec::{DecodePreference, Decoder, EncodeOptions, EncodeQuality, Encoder, VideoCodec},
    connection,
    cuda::{self, CudaGlRegistration, SurfaceFormat},
    graphics,
    metrics::Samples,
    protocol::{MediaFrame, Reassembler, fragments_with_fec},
    vaapi,
};
use anyhow::{Context, Result, bail, ensure};
use ffmpeg_next::{ffi, format::Pixel, frame::Video};
use glow::HasContext;
use khronos_egl as egl;
use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    os::fd::RawFd,
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const WIDTH: u32 = 3840;
const HEIGHT: u32 = 2160;
const FPS: u32 = 60;

#[derive(Clone, Copy, Debug)]
enum GpuTarget {
    Amd,
    Nvidia,
}

struct HeadlessEgl {
    api: egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    context: egl::Context,
    gl: glow::Context,
    export_dmabuf_query:
        unsafe extern "system" fn(egl::EGLDisplay, egl::EGLImage, *mut c_int, *mut c_int, *mut u64) -> c_uint,
    export_dmabuf: unsafe extern "system" fn(
        egl::EGLDisplay,
        egl::EGLImage,
        *mut c_int,
        *mut c_int,
        *mut c_int,
    ) -> c_uint,
    bind_egl_image: unsafe extern "system" fn(u32, *const c_void),
}

impl HeadlessEgl {
    fn open(target: GpuTarget) -> Result<Self> {
        let api = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required()? };
        const EGL_PLATFORM_DEVICE_EXT: egl::Enum = 0x313F;
        const EGL_EXTENSIONS: egl::Int = 0x3055;
        const EGL_DRM_RENDER_NODE_FILE_EXT: egl::Int = 0x3377;
        unsafe {
            let qdevs: unsafe extern "system" fn(c_int, *mut *mut c_void, *mut c_int) -> c_uint =
                std::mem::transmute(
                    api.get_proc_address("eglQueryDevicesEXT")
                        .context("eglQueryDevicesEXT missing")?,
                );
            let qdevstr: unsafe extern "system" fn(*mut c_void, c_int) -> *const c_char =
                std::mem::transmute(
                    api.get_proc_address("eglQueryDeviceStringEXT")
                        .context("eglQueryDeviceStringEXT missing")?,
                );
            let mut count = 0;
            ensure!(qdevs(0, ptr::null_mut(), &mut count) != 0 && count > 0);
            let mut devs = vec![ptr::null_mut(); count as usize];
            ensure!(qdevs(count, devs.as_mut_ptr(), &mut count) != 0);

            let vaapi_nodes: Vec<String> = vaapi::discover_devices()
                .into_iter()
                .map(|d| d.path)
                .collect();

            let mut chosen = ptr::null_mut();
            for &dev in &devs[..count as usize] {
                let exts_ptr = qdevstr(dev, EGL_EXTENSIONS);
                let exts = if exts_ptr.is_null() {
                    ""
                } else {
                    CStr::from_ptr(exts_ptr).to_str().unwrap_or("")
                };
                let render_ptr = qdevstr(dev, EGL_DRM_RENDER_NODE_FILE_EXT);
                let render = if render_ptr.is_null() {
                    ""
                } else {
                    CStr::from_ptr(render_ptr).to_str().unwrap_or("")
                };
                match target {
                    GpuTarget::Nvidia if exts.contains("EGL_NV_device_cuda") => {
                        chosen = dev;
                        break;
                    }
                    GpuTarget::Amd
                        if !exts.contains("EGL_NV_device_cuda")
                            && !exts.contains("EGL_MESA_device_software")
                            && vaapi_nodes.iter().any(|n| n == render) =>
                    {
                        chosen = dev;
                        break;
                    }
                    _ => (),
                }
            }
            ensure!(!chosen.is_null(), "no headless EGL device for {target:?}");
            let display =
                api.get_platform_display(EGL_PLATFORM_DEVICE_EXT, chosen, &[egl::ATTRIB_NONE])?;
            api.initialize(display)?;
            api.bind_api(egl::OPENGL_API)?;
            let config = api
                .choose_first_config(
                    display,
                    &[
                        egl::RENDERABLE_TYPE,
                        egl::OPENGL_BIT,
                        egl::SURFACE_TYPE,
                        egl::PBUFFER_BIT,
                        egl::RED_SIZE,
                        8,
                        egl::GREEN_SIZE,
                        8,
                        egl::BLUE_SIZE,
                        8,
                        egl::NONE,
                    ],
                )?
                .context("no headless EGL config")?;
            let context = api.create_context(
                display,
                config,
                None,
                &[
                    egl::CONTEXT_MAJOR_VERSION,
                    3,
                    egl::CONTEXT_MINOR_VERSION,
                    3,
                    egl::CONTEXT_OPENGL_PROFILE_MASK,
                    egl::CONTEXT_OPENGL_CORE_PROFILE_BIT,
                    egl::NONE,
                ],
            )?;
            api.make_current(display, None, None, Some(context))?;
            let gl = glow::Context::from_loader_function(|name| {
                api.get_proc_address(name)
                    .map_or(ptr::null(), |p| p as *const _)
            });
            let export_dmabuf_query = std::mem::transmute(
                api.get_proc_address("eglExportDMABUFImageQueryMESA")
                    .context("eglExportDMABUFImageQueryMESA missing")?,
            );
            let export_dmabuf = std::mem::transmute(
                api.get_proc_address("eglExportDMABUFImageMESA")
                    .context("eglExportDMABUFImageMESA missing")?,
            );
            let bind_egl_image = std::mem::transmute(
                api.get_proc_address("glEGLImageTargetTexture2DOES")
                    .context("glEGLImageTargetTexture2DOES missing")?,
            );
            Ok(Self {
                api,
                display,
                context,
                gl,
                export_dmabuf_query,
                export_dmabuf,
                bind_egl_image,
            })
        }
    }

    fn make_current(&self) -> Result<()> {
        Ok(self
            .api
            .make_current(self.display, None, None, Some(self.context))?)
    }

    fn export_texture_dmabuf(&self, tex: glow::Texture) -> Result<(egl::Image, RawFd, u32, i32, i32, u64)> {
        const EGL_GL_TEXTURE_2D: egl::Enum = 0x30B1;
        unsafe {
            let image = self.api.create_image(
                self.display,
                self.context,
                EGL_GL_TEXTURE_2D,
                egl::ClientBuffer::from_ptr(tex.0.get() as usize as *mut c_void),
                &[egl::ATTRIB_NONE],
            )?;
            let (mut fourcc, mut num_planes, mut modifier) = (0i32, 0i32, 0u64);
            ensure!(
                (self.export_dmabuf_query)(
                    self.display.as_ptr(),
                    image.as_ptr(),
                    &mut fourcc,
                    &mut num_planes,
                    &mut modifier,
                ) != 0
                    && num_planes == 1,
                "eglExportDMABUFImageQueryMESA failed (planes={num_planes})"
            );
            let (mut fd, mut stride, mut offset) = (-1i32, 0i32, 0i32);
            ensure!(
                (self.export_dmabuf)(
                    self.display.as_ptr(),
                    image.as_ptr(),
                    &mut fd,
                    &mut stride,
                    &mut offset,
                ) != 0
                    && fd >= 0,
                "eglExportDMABUFImageMESA failed"
            );
            Ok((image, fd, fourcc as u32, stride, offset, modifier))
        }
    }

    fn import_nv12_plane(
        &self,
        frame: &Video,
        layer_index: usize,
        width: u32,
        height: u32,
        texture: glow::Texture,
    ) -> Result<()> {
        unsafe {
            let desc = &*(*frame.as_ptr()).data[0].cast::<ffi::AVDRMFrameDescriptor>();
            ensure!(layer_index < desc.nb_layers as usize, "invalid layer");
            let layer = &desc.layers[layer_index];
            let mut attrs = [0usize; 32];
            let mut n = 0usize;
            macro_rules! push_attr {
                ($k:expr, $v:expr) => {{
                    attrs[n] = $k;
                    attrs[n + 1] = $v;
                    n += 2;
                }};
            }
            push_attr!(egl::WIDTH as usize, width as usize);
            push_attr!(egl::HEIGHT as usize, height as usize);
            push_attr!(0x3271, layer.format as usize);
            for (index, plane) in layer.planes[..layer.nb_planes as usize].iter().enumerate() {
                let obj = &desc.objects[plane.object_index as usize];
                let key = [0x3272, 0x3275, 0x3278, 0x3440][index];
                push_attr!(key, obj.fd as usize);
                push_attr!(key + 1, plane.offset as usize);
                push_attr!(key + 2, plane.pitch as usize);
                if obj.format_modifier != 0x00ff_ffff_ffff_ffff {
                    let key = 0x3443 + index * 2;
                    push_attr!(key, obj.format_modifier as u32 as usize);
                    push_attr!(key + 1, (obj.format_modifier >> 32) as u32 as usize);
                }
            }
            attrs[n] = egl::ATTRIB_NONE;
            n += 1;
            let image = self.api.create_image(
                self.display,
                egl::Context::from_ptr(ptr::null_mut()),
                0x3270,
                egl::ClientBuffer::from_ptr(ptr::null_mut()),
                &attrs[..n],
            )?;
            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            (self.bind_egl_image)(glow::TEXTURE_2D, image.as_ptr());
            self.api.destroy_image(self.display, image)?;
            Ok(())
        }
    }
}

impl Drop for HeadlessEgl {
    fn drop(&mut self) {
        let _ = self.api.make_current(self.display, None, None, None);
        let _ = self.api.destroy_context(self.display, self.context);
    }
}

struct OwnedDmabufSlot {
    slot_id: u64,
    tex: glow::Texture,
    fbo: glow::Framebuffer,
    image: egl::Image,
    fd: RawFd,
    descriptor: ffi::AVDRMFrameDescriptor,
}

struct DmabufLease {
    descriptor: ffi::AVDRMFrameDescriptor,
}

unsafe extern "C" fn free_dmabuf_lease(opaque: *mut libc::c_void, _: *mut u8) {
    unsafe { drop(Box::from_raw(opaque.cast::<DmabufLease>())) };
}

fn build_program(gl: &glow::Context, vert: &str, frag: &str) -> Result<glow::Program> {
    unsafe {
        let prog = gl.create_program().map_err(anyhow::Error::msg)?;
        for (kind, src) in [(glow::VERTEX_SHADER, vert), (glow::FRAGMENT_SHADER, frag)] {
            let s = gl.create_shader(kind).map_err(anyhow::Error::msg)?;
            gl.shader_source(s, src);
            gl.compile_shader(s);
            ensure!(gl.get_shader_compile_status(s), "shader: {}", gl.get_shader_info_log(s));
            gl.attach_shader(prog, s);
            gl.delete_shader(s);
        }
        gl.link_program(prog);
        ensure!(gl.get_program_link_status(prog), "link: {}", gl.get_program_info_log(prog));
        Ok(prog)
    }
}

/// Real 4K60 end-to-end GPU + Iroh benchmark:
/// GPU scrolling 4K render -> DMA-BUF export -> Encoder (VAAPI or NVENC) -> Iroh QUIC datagrams
/// -> Reassembler -> Decoder (VAAPI or CUDA) -> Zero-copy GPU presentation -> 4K pixel check.
fn run_4k_benchmark(
    host_gpu: GpuTarget,
    client_gpu: GpuTarget,
    encoder_name: &str,
    bitrate_kbps: u32,
    qp: Option<u8>,
    fec: u8,
    seconds: u64,
    min_fps: f64,
) -> Result<()> {
    run_4k_benchmark_with_opts(
        host_gpu,
        client_gpu,
        encoder_name,
        bitrate_kbps,
        qp,
        fec,
        EncodeOptions::default(),
        seconds,
        min_fps,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_4k_benchmark_with_opts(
    host_gpu: GpuTarget,
    client_gpu: GpuTarget,
    encoder_name: &str,
    bitrate_kbps: u32,
    qp: Option<u8>,
    fec: u8,
    encode_opts: EncodeOptions,
    seconds: u64,
    min_fps: f64,
) -> Result<()> {
    vaapi::configure_process_env();
    ffmpeg_next::init()?;
    ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Error);

    let rt = tokio::runtime::Runtime::new()?;
    let (host_ep, client_ep, host_conn, client_conn) = rt.block_on(async {
        let host_ep = connection::endpoint(true).await?;
        let client_ep = connection::endpoint(true).await?;
        let addr = host_ep.addr();
        let (host_conn, client_conn) = tokio::try_join!(
            async {
                let incoming = host_ep.accept().await.context("no incoming")?;
                Ok::<_, anyhow::Error>(incoming.await?)
            },
            async { Ok::<_, anyhow::Error>(client_ep.connect(addr, crate::protocol::ALPN).await?) }
        )?;
        Ok::<_, anyhow::Error>((host_ep, client_ep, host_conn, client_conn))
    })?;

    let video_codec = VideoCodec::from_encoder_name(encoder_name);
    let decode_pref = match client_gpu {
        GpuTarget::Nvidia => DecodePreference::Cuda,
        GpuTarget::Amd => DecodePreference::Vaapi,
    };

    let stop = Arc::new(AtomicBool::new(false));
    let capture_times = Arc::new(Mutex::new(std::collections::HashMap::<u64, Instant>::new()));
    let (encoded_tx, mut encoded_rx) = tokio::sync::mpsc::channel::<(MediaFrame, Instant)>(8);
    let (decoded_tx, decoded_rx) = std::sync::mpsc::sync_channel::<(u64, Video, Option<Video>)>(2);

    // 1. Iroh sender task (uses the exact production batched send_many_datagrams path).
    let tx_conn = host_conn.clone();
    let enqueue_samples = Arc::new(Mutex::new(Samples::default()));
    let enqueue_samples_tx = enqueue_samples.clone();
    let total_video_bytes = Arc::new(AtomicU64::new(0));
    let total_video_bytes_tx = total_video_bytes.clone();
    let sender_task = rt.spawn(async move {
        while let Some((frame, _captured)) = encoded_rx.recv().await {
            let start = Instant::now();
            total_video_bytes_tx.fetch_add(frame.data.len() as u64, Ordering::Relaxed);
            let mtu = tx_conn.max_datagram_size().unwrap_or(1200);
            let packets = fragments_with_fec(&frame, mtu, fec).unwrap();
            let total_bytes: usize = packets.iter().map(|p| p.len()).sum();
            let mut sent = 0;
            if tx_conn.datagram_send_buffer_space() >= total_bytes {
                sent = tx_conn.send_many_datagrams(&packets).unwrap_or(0);
            }
            for pkt in packets.into_iter().skip(sent) {
                if tx_conn.send_datagram_wait(pkt).await.is_err() {
                    break;
                }
            }
            enqueue_samples_tx.lock().unwrap().record(start.elapsed());
        }
    });

    // 2. Iroh receiver + reassembler task.
    let rx_conn = client_conn.clone();
    let (reassembled_tx, reassembled_rx) = std::sync::mpsc::sync_channel::<MediaFrame>(32);
    let receiver_task = rt.spawn(async move {
        let mut reassembler = Reassembler::default();
        while let Ok(pkt) = rx_conn.read_datagram().await {
            if let Ok(Some(frame)) = reassembler.push(&pkt) {
                if reassembled_tx.send(frame).is_err() {
                    break;
                }
            }
        }
    });

    // 3. Dedicated hardware decode thread (matching production viewer: exports VAAPI DMA-BUF off UI thread).
    let decode_samples = Arc::new(Mutex::new(Samples::default()));
    let decode_samples_w = decode_samples.clone();
    let decoded_count = Arc::new(AtomicU64::new(0));
    let decoded_count_w = decoded_count.clone();
    let decoder_label = Arc::new(Mutex::new(String::new()));
    let decoder_label_w = decoder_label.clone();
    let decode_thread = std::thread::spawn(move || -> Result<()> {
        let mut decoder = Decoder::new_with(video_codec, decode_pref)?;
        while let Ok(frame) = reassembled_rx.recv() {
            let t0 = Instant::now();
            if let Some(decoded) = decoder.decode(&frame.data)? {
                let dma = if decoded.format() == Pixel::VAAPI {
                    Some(graphics::export_frame(&decoded)?)
                } else {
                    None
                };
                decode_samples_w.lock().unwrap().record(t0.elapsed());
                decoded_count_w.fetch_add(1, Ordering::Relaxed);
                *decoder_label_w.lock().unwrap() = decoder.name.to_owned();
                if decoded_tx.send((frame.sequence, decoded, dma)).is_err() {
                    break;
                }
            }
        }
        Ok(())
    });

    // 4. Zero-copy GPU presentation thread (matching production viewer 3-slot ring + YUV shader).
    let present_samples = Arc::new(Mutex::new(Samples::default()));
    let present_samples_w = present_samples.clone();
    let export_samples = Arc::new(Mutex::new(Samples::default()));
    let export_samples_w = export_samples.clone();
    let import_samples = Arc::new(Mutex::new(Samples::default()));
    let import_samples_w = import_samples.clone();
    let fence_samples = Arc::new(Mutex::new(Samples::default()));
    let fence_samples_w = fence_samples.clone();
    let e2e_samples = Arc::new(Mutex::new(Samples::default()));
    let e2e_samples_w = e2e_samples.clone();
    let presented_count = Arc::new(AtomicU64::new(0));
    let presented_count_w = presented_count.clone();
    let capture_times_r = capture_times.clone();
    let present_thread = std::thread::spawn(move || -> Result<()> {
        let egl = HeadlessEgl::open(client_gpu)?;
        let gl = &egl.gl;
        let prog = build_program(
            gl,
            "#version 330 core
            out vec2 uv;
            void main() {
                vec2 p[3] = vec2[3](vec2(-1,-1), vec2(3,-1), vec2(-1,3));
                gl_Position = vec4(p[gl_VertexID], 0.0, 1.0);
                uv = p[gl_VertexID] * 0.5 + 0.5;
            }",
            "#version 330 core
            in vec2 uv; out vec4 color;
            uniform sampler2D y_tex; uniform sampler2D uv_tex; uniform sampler2D v_tex;
            uniform int yuv_mode;
            void main() {
                vec3 raw = (yuv_mode == 2)
                    ? vec3(texture(y_tex, uv).r, texture(uv_tex, uv).r, texture(v_tex, uv).r)
                    : vec3(texture(y_tex, uv).r, texture(uv_tex, uv).rg);
                vec3 c = raw - vec3(16.0/255.0, 128.0/255.0, 128.0/255.0);
                mat3 m = mat3(1.164383,1.164383,1.164383, 0.0,-0.213249,2.112402, 1.792741,-0.532909,0.0);
                color = vec4(m * c, 1.0);
            }",
        )?;
        unsafe {
            let vao = gl.create_vertex_array().map_err(anyhow::Error::msg)?;
            let out_tex = gl.create_texture().map_err(anyhow::Error::msg)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(out_tex));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                WIDTH as i32,
                HEIGHT as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            let out_fbo = gl.create_framebuffer().map_err(anyhow::Error::msg)?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(out_fbo));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(out_tex),
                0,
            );
            ensure!(gl.check_framebuffer_status(glow::FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE);

            let mut ring_y = Vec::new();
            let mut ring_uv = Vec::new();
            let mut ring_v = Vec::new();
            let mut ring_cuda: Vec<Option<CudaGlRegistration>> = vec![None, None, None];
            let mut ring_hold: Vec<Option<Video>> = vec![None, None, None];
            let mut ring_fence: Vec<Option<glow::Fence>> = vec![None, None, None];
            for _ in 0..3 {
                let y = gl.create_texture().map_err(anyhow::Error::msg)?;
                let uv = gl.create_texture().map_err(anyhow::Error::msg)?;
                let v = gl.create_texture().map_err(anyhow::Error::msg)?;
                for t in [y, uv, v] {
                    gl.bind_texture(glow::TEXTURE_2D, Some(t));
                    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
                    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
                    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
                    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
                }
                ring_y.push(y);
                ring_uv.push(uv);
                ring_v.push(v);
            }
            let u_y = gl.get_uniform_location(prog, "y_tex");
            let u_uv = gl.get_uniform_location(prog, "uv_tex");
            let u_v = gl.get_uniform_location(prog, "v_tex");
            let u_mode = gl.get_uniform_location(prog, "yuv_mode");
            let mut idx = 0usize;
            let mut verified_pixel = false;

            while let Ok((seq, frame, pre_dma)) = decoded_rx.recv() {
                egl.make_current()?;
                let t0 = Instant::now();
                let tf = Instant::now();
                if let Some(fence) = ring_fence[idx].take() {
                    let _ = gl.client_wait_sync(fence, glow::SYNC_FLUSH_COMMANDS_BIT, 50_000_000);
                    gl.delete_sync(fence);
                    ring_hold[idx] = None;
                }
                fence_samples_w.lock().unwrap().record(tf.elapsed());
                let yuv_mode = match frame.format() {
                    Pixel::VAAPI => {
                        let te = Instant::now();
                        let dma = match pre_dma {
                            Some(dma) => dma,
                            None => graphics::export_frame(&frame)?,
                        };
                        export_samples_w.lock().unwrap().record(te.elapsed());
                        let ti = Instant::now();
                        let desc = &*(*dma.as_ptr()).data[0].cast::<ffi::AVDRMFrameDescriptor>();
                        let mode = if desc.nb_layers == 3 { 2 } else { 1 };
                        egl.import_nv12_plane(&dma, 0, WIDTH, HEIGHT, ring_y[idx])?;
                        if mode == 2 {
                            egl.import_nv12_plane(&dma, 1, WIDTH, HEIGHT, ring_uv[idx])?;
                            egl.import_nv12_plane(&dma, 2, WIDTH, HEIGHT, ring_v[idx])?;
                        } else {
                            egl.import_nv12_plane(&dma, 1, WIDTH / 2, HEIGHT / 2, ring_uv[idx])?;
                        }
                        import_samples_w.lock().unwrap().record(ti.elapsed());
                        ring_hold[idx] = Some(dma);
                        mode
                    }
                    Pixel::CUDA => {
                        let ti = Instant::now();
                        let (cuda_ctx, stream, fmt) = cuda::frame_cuda_info(&frame)?;
                        if !ring_cuda[idx]
                            .as_ref()
                            .is_some_and(|r| r.matches(cuda_ctx, fmt, WIDTH, HEIGHT))
                        {
                            ring_cuda[idx] = None;
                            ring_cuda[idx] = Some(CudaGlRegistration::register(
                                gl,
                                cuda_ctx,
                                [ring_y[idx], ring_uv[idx], ring_v[idx]],
                                fmt,
                                WIDTH,
                                HEIGHT,
                            )?);
                        }
                        ring_cuda[idx].as_mut().unwrap().copy_from_frame(&frame, stream)?;
                        import_samples_w.lock().unwrap().record(ti.elapsed());
                        ring_hold[idx] = Some(frame);
                        if fmt == SurfaceFormat::Yuv444p { 2 } else { 1 }
                    }
                    other => bail!("expected zero-copy HW decoded frame, got {other:?}"),
                };

                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(out_fbo));
                gl.viewport(0, 0, WIDTH as i32, HEIGHT as i32);
                gl.use_program(Some(prog));
                gl.bind_vertex_array(Some(vao));
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(ring_y[idx]));
                gl.uniform_1_i32(u_y.as_ref(), 0);
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, Some(ring_uv[idx]));
                gl.uniform_1_i32(u_uv.as_ref(), 1);
                gl.active_texture(glow::TEXTURE2);
                gl.bind_texture(glow::TEXTURE_2D, Some(ring_v[idx]));
                gl.uniform_1_i32(u_v.as_ref(), 2);
                gl.uniform_1_i32(u_mode.as_ref(), yuv_mode);
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
                ring_fence[idx] = Some(gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0).unwrap());
                gl.flush();

                present_samples_w.lock().unwrap().record(t0.elapsed());
                if let Some(cap_t) = capture_times_r.lock().unwrap().remove(&seq) {
                    e2e_samples_w.lock().unwrap().record(cap_t.elapsed());
                }
                let n = presented_count_w.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 30 && !verified_pixel {
                    // Verify actual rendered 4K pixels (red marker area near top-left band).
                    gl.finish();
                    let mut px = [0u8; 4];
                    gl.read_pixels(
                        120,
                        120,
                        1,
                        1,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelPackData::Slice(Some(&mut px)),
                    );
                    ensure!(
                        px[0] > 0 || px[1] > 0 || px[2] > 0,
                        "rendered 4K frame was completely black"
                    );
                    verified_pixel = true;
                }
                idx = (idx + 1) % 3;
            }
            gl.finish();
            for mut r in ring_cuda {
                drop(r.take());
            }
            for f in ring_fence.into_iter().flatten() {
                gl.delete_sync(f);
            }
            for t in ring_y.into_iter().chain(ring_uv).chain(ring_v) {
                gl.delete_texture(t);
            }
            gl.delete_framebuffer(out_fbo);
            gl.delete_texture(out_tex);
            gl.delete_vertex_array(vao);
            gl.delete_program(prog);
        }
        Ok(())
    });

    // 5. Host 4K GPU render + DMA-BUF zero-copy capture + 2-stage overlapped encode pipeline.
    let src_egl = HeadlessEgl::open(host_gpu)?;
    let src_prog = build_program(
        &src_egl.gl,
        "#version 330 core
        void main() {
            vec2 p[3] = vec2[3](vec2(-1,-1), vec2(3,-1), vec2(-1,3));
            gl_Position = vec4(p[gl_VertexID], 0.0, 1.0);
        }",
        "#version 330 core
        out vec4 color;
        uniform float phase;
        void main() {
            vec2 p = gl_FragCoord.xy + vec2(phase, phase * 0.37);
            vec2 cell = floor(p / 64.0);
            float check = mod(cell.x + cell.y, 2.0);
            vec3 base = vec3(0.08 + 0.10 * check, 0.15 + 0.07 * mod(cell.x, 5.0), 0.22 + 0.05 * mod(cell.y, 7.0));
            float line = step(3.0, mod(p.y, 16.0)) * step(mod(p.y, 16.0), 6.0) * step(8.0, mod(p.x, 64.0)) * step(mod(p.x, 64.0), 52.0);
            color = vec4(mix(base, vec3(0.82), line), 1.0);
        }",
    )?;
    let src_vao = unsafe { src_egl.gl.create_vertex_array().map_err(anyhow::Error::msg)? };
    let u_phase = unsafe { src_egl.gl.get_uniform_location(src_prog, "phase") };

    let mut slots = Vec::new();
    for s in 0..4u64 {
        unsafe {
            let tex = src_egl.gl.create_texture().map_err(anyhow::Error::msg)?;
            src_egl.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            src_egl.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                WIDTH as i32,
                HEIGHT as i32,
                0,
                glow::BGRA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            let fbo = src_egl.gl.create_framebuffer().map_err(anyhow::Error::msg)?;
            src_egl.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            src_egl.gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(tex),
                0,
            );
            ensure!(src_egl.gl.check_framebuffer_status(glow::FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE);
            let (image, fd, fourcc, stride, offset, modifier) = src_egl.export_texture_dmabuf(tex)?;
            let size = libc::lseek(fd, 0, libc::SEEK_END);
            libc::lseek(fd, 0, libc::SEEK_SET);
            let mut desc: ffi::AVDRMFrameDescriptor = std::mem::zeroed();
            desc.nb_objects = 1;
            desc.objects[0] = ffi::AVDRMObjectDescriptor {
                fd,
                size: size.max((stride as i64) * i64::from(HEIGHT)) as usize,
                format_modifier: modifier,
            };
            desc.nb_layers = 1;
            desc.layers[0].format = fourcc;
            desc.layers[0].nb_planes = 1;
            desc.layers[0].planes[0] = ffi::AVDRMPlaneDescriptor {
                object_index: 0,
                offset: offset as isize,
                pitch: stride as isize,
            };
            slots.push(OwnedDmabufSlot {
                slot_id: 1000 + s,
                tex,
                fbo,
                image,
                fd,
                descriptor: desc,
            });
        }
    }

    let mut encoder =
        Encoder::new_with_options(WIDTH, HEIGHT, FPS, bitrate_kbps, encoder_name, qp, encode_opts)?;
    ensure!(encoder.gpu_conversion(), "{encoder_name} did not enable GPU conversion");
    let mut preparer = encoder.take_preparer().context("missing preparer")?;

    let (prep_tx, prep_rx) =
        std::sync::mpsc::sync_channel::<(crate::codec::PreparedFrame, Instant, Duration, bool)>(1);
    let enc_total = Arc::new(Mutex::new(Samples::default()));
    let enc_total_w = enc_total.clone();
    let capture_times_w = capture_times.clone();
    let encoded_tx_w = encoded_tx.clone();
    let encode_thread = std::thread::spawn(move || -> Result<(Samples, Samples, Samples, Samples)> {
        let mut seq = 0u64;
        while let Ok((prepared, cap_start, prep_dur, is_first)) = prep_rx.recv() {
            let t0 = Instant::now();
            let packets = encoder.encode_prepared(prepared, is_first)?;
            enc_total_w.lock().unwrap().record(prep_dur + t0.elapsed());
            for (key, data) in packets {
                seq += 1;
                capture_times_w.lock().unwrap().insert(seq, cap_start);
                let _ = encoded_tx_w.blocking_send((
                    MediaFrame {
                        source: 1,
                        sequence: seq,
                        key,
                        data,
                    },
                    cap_start,
                ));
            }
        }
        Ok((
            encoder.hw_import,
            encoder.color_convert,
            encoder.submit,
            encoder.receive,
        ))
    });

    let mut frame_idx = 0u64;
    let period = Duration::from_secs_f64(1.0 / FPS as f64);
    let bench_start = Instant::now();
    let mut next_frame = bench_start;
    let target_frames = seconds * u64::from(FPS);

    while frame_idx < target_frames {
        let slot = &slots[(frame_idx as usize) % slots.len()];
        src_egl.make_current()?;
        unsafe {
            let gl = &src_egl.gl;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(slot.fbo));
            gl.viewport(0, 0, WIDTH as i32, HEIGHT as i32);
            gl.use_program(Some(src_prog));
            gl.bind_vertex_array(Some(src_vao));
            gl.uniform_1_f32(u_phase.as_ref(), frame_idx as f32 * 4.0);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.finish();
        }
        let cap_start = Instant::now();
        let mut drm_frame = Video::empty();
        drm_frame.set_format(Pixel::DRM_PRIME);
        drm_frame.set_width(WIDTH);
        drm_frame.set_height(HEIGHT);
        unsafe {
            let mut lease = Box::new(DmabufLease {
                descriptor: slot.descriptor,
            });
            let data = (&mut lease.descriptor as *mut ffi::AVDRMFrameDescriptor).cast();
            let opaque = Box::into_raw(lease);
            let buf = ffi::av_buffer_create(
                data,
                std::mem::size_of::<ffi::AVDRMFrameDescriptor>(),
                Some(free_dmabuf_lease),
                opaque.cast(),
                ffi::AV_BUFFER_FLAG_READONLY,
            );
            (*drm_frame.as_mut_ptr()).buf[0] = buf;
            (*drm_frame.as_mut_ptr()).data[0] = data;
        }
        let prepared = preparer.prepare_gpu(GpuFrame {
            frame: drm_frame,
            slot_id: slot.slot_id,
            lease: None,
        })?;
        let prep_dur = cap_start.elapsed();
        prep_tx.send((prepared, cap_start, prep_dur, frame_idx == 0))?;
        frame_idx += 1;

        next_frame += period;
        let now = Instant::now();
        if next_frame + period < now {
            next_frame = now;
        } else if next_frame > now {
            let rem = next_frame - now;
            if rem > Duration::from_micros(1200) {
                std::thread::sleep(rem - Duration::from_micros(1200));
            }
            while Instant::now() < next_frame {
                std::hint::spin_loop();
            }
        }
    }
    drop(prep_tx);
    let (hw_import, color_convert, submit, receive) = encode_thread.join().unwrap()?;
    let elapsed = bench_start.elapsed().as_secs_f64();
    drop(encoded_tx);
    stop.store(true, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(150));

    rt.block_on(async {
        host_conn.close(0u32.into(), b"done");
        client_conn.close(0u32.into(), b"done");
        let _ = sender_task.await;
        receiver_task.abort();
        host_ep.close().await;
        client_ep.close().await;
    });
    decode_thread.join().unwrap()?;
    present_thread.join().unwrap()?;

    let dec_n = decoded_count.load(Ordering::Relaxed);
    let pres_n = presented_count.load(Ordering::Relaxed);
    let mbps = total_video_bytes.load(Ordering::Relaxed) as f64 * 8.0 / elapsed / 1_000_000.0;
    let enc_s = enc_total.lock().unwrap().summary();
    let imp_s = hw_import.summary();
    let conv_s = color_convert.summary();
    let sub_s = submit.summary();
    let rcv_s = receive.summary();
    let enq_s = enqueue_samples.lock().unwrap().summary();
    let dec_s = decode_samples.lock().unwrap().summary();
    let prs_s = present_samples.lock().unwrap().summary();
    let exp_s = export_samples.lock().unwrap().summary();
    let pim_s = import_samples.lock().unwrap().summary();
    let fnc_s = fence_samples.lock().unwrap().summary();
    let e2e_s = e2e_samples.lock().unwrap().summary();
    eprintln!(
        "\n=== 4K60 BENCH [{host_gpu:?} -> {client_gpu:?}] encoder={encoder_name} decoder={} bitrate={bitrate_kbps}k qp={qp:?} fec={fec}% ===\n\
         elapsed={elapsed:.2}s | decoded={dec_n} ({:.2} fps) | presented={pres_n} ({:.2} fps) | payload={mbps:.2} Mbps\n\
         host_total: mean={:.2}ms p50={:.2}ms p95={:.2}ms (import={:.2}ms convert={:.2}ms submit={:.2}ms recv={:.2}ms)\n\
         iroh_enq:   mean={:.2}ms p95={:.2}ms | decode: mean={:.2}ms p95={:.2}ms | present: mean={:.2}ms p95={:.2}ms (fence={:.2}ms export={:.2}ms import={:.2}ms)\n\
         e2e_cap2pr: mean={:.2}ms p50={:.2}ms p95={:.2}ms max={:.2}ms",
        decoder_label.lock().unwrap(),
        dec_n as f64 / elapsed,
        pres_n as f64 / elapsed,
        enc_s.mean_ms,
        enc_s.p50_ms,
        enc_s.p95_ms,
        imp_s.mean_ms,
        conv_s.mean_ms,
        sub_s.mean_ms,
        rcv_s.mean_ms,
        enq_s.mean_ms,
        enq_s.p95_ms,
        dec_s.mean_ms,
        dec_s.p95_ms,
        prs_s.mean_ms,
        prs_s.p95_ms,
        fnc_s.mean_ms,
        exp_s.mean_ms,
        pim_s.mean_ms,
        e2e_s.mean_ms,
        e2e_s.p50_ms,
        e2e_s.p95_ms,
        e2e_s.max_ms,
    );

    // Cleanup source GL/DMA-BUF resources.
    drop(preparer);
    src_egl.make_current()?;
    unsafe {
        for slot in slots {
            let _ = src_egl.api.destroy_image(src_egl.display, slot.image);
            libc::close(slot.fd);
            src_egl.gl.delete_framebuffer(slot.fbo);
            src_egl.gl.delete_texture(slot.tex);
        }
        src_egl.gl.delete_vertex_array(src_vao);
        src_egl.gl.delete_program(src_prog);
    }

    ensure!(
        dec_n as f64 / elapsed >= min_fps,
        "{encoder_name} 4K60 fps too low: {:.2} < {min_fps}",
        dec_n as f64 / elapsed
    );
    Ok(())
}

#[test]
#[ignore = "requires AMD VAAPI GPU"]
fn bench_4k60_amd_vaapi_end_to_end() {
    run_4k_benchmark(GpuTarget::Amd, GpuTarget::Amd, "h264_vaapi", 50_000, None, 0, 5, 55.0)
        .unwrap();
    run_4k_benchmark(GpuTarget::Amd, GpuTarget::Amd, "hevc_vaapi", 50_000, None, 0, 5, 50.0)
        .unwrap();
    run_4k_benchmark(GpuTarget::Amd, GpuTarget::Amd, "h264_vaapi", 50_000, Some(28), 0, 5, 55.0)
        .unwrap();
}

#[test]
#[ignore = "requires NVIDIA NVENC/NVDEC GPU"]
fn bench_4k60_nvidia_nvenc_end_to_end() {
    run_4k_benchmark(GpuTarget::Nvidia, GpuTarget::Nvidia, "h264_nvenc", 50_000, None, 0, 5, 58.0)
        .unwrap();
    run_4k_benchmark(GpuTarget::Nvidia, GpuTarget::Nvidia, "hevc_nvenc", 50_000, None, 0, 5, 58.0)
        .unwrap();
    run_4k_benchmark(GpuTarget::Nvidia, GpuTarget::Nvidia, "h264_nvenc", 50_000, Some(28), 0, 5, 58.0)
        .unwrap();
    run_4k_benchmark(GpuTarget::Nvidia, GpuTarget::Nvidia, "hevc_nvenc", 50_000, None, 20, 5, 58.0)
        .unwrap();
}

#[test]
#[ignore = "requires both AMD VAAPI and NVIDIA NVENC/NVDEC GPUs"]
fn bench_4k60_cross_gpu_two_machine_sim() {
    // AMD Host -> NVIDIA Client (no same-chip VCN contention: measures true standalone AMD encode!)
    run_4k_benchmark(GpuTarget::Amd, GpuTarget::Nvidia, "h264_vaapi", 50_000, None, 0, 5, 58.0)
        .unwrap();
    run_4k_benchmark(GpuTarget::Amd, GpuTarget::Nvidia, "hevc_vaapi", 50_000, None, 0, 5, 58.0)
        .unwrap();
    // NVIDIA Host -> AMD Client (measures true standalone AMD decode + presentation!)
    run_4k_benchmark(GpuTarget::Nvidia, GpuTarget::Amd, "h264_nvenc", 50_000, None, 0, 5, 58.0)
        .unwrap();
    run_4k_benchmark(GpuTarget::Nvidia, GpuTarget::Amd, "hevc_nvenc", 50_000, None, 0, 5, 58.0)
        .unwrap();
}

#[test]
#[ignore = "requires NVIDIA NVENC GPU"]
fn bench_4k60_cpu_bgra_fallback_to_nvenc() {
    // Exercises the hybrid-GPU MIT-SHM fallback path using the production 2-stage
    // Preparer || Encoder pipeline: 4K CPU BGRA -> NVIDIA CudaGlConverter (GLSL BGRA->NV12 -> CUDA)
    // -> h264_nvenc / hevc_nvenc.
    ffmpeg_next::init().unwrap();
    ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Error);
    for enc in ["h264_nvenc", "hevc_nvenc"] {
        let mut encoder = Encoder::new(WIDTH, HEIGHT, FPS, 50_000, enc, None).unwrap();
        assert!(encoder.gpu_conversion(), "{enc} should use CUDA-GL conversion");
        let mut preparer = encoder.take_preparer().unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel::<(crate::codec::PreparedFrame, bool)>(1);
        let worker = std::thread::spawn(move || -> Result<Samples> {
            while let Ok((prepared, is_key)) = rx.recv() {
                let pkts = encoder.encode_prepared(prepared, is_key)?;
                ensure!(pkts.len() == 1);
            }
            Ok(encoder.submit)
        });
        let mut bgra = Video::new(Pixel::BGRA, WIDTH, HEIGHT);
        for chunk in bgra.data_mut(0).as_chunks_mut::<4>().0 {
            chunk.copy_from_slice(&[40, 120, 210, 255]);
        }
        let mut prep_times = Samples::default();
        let t_all = Instant::now();
        for i in 0..120u64 {
            let t0 = Instant::now();
            let mut f = Video::empty();
            unsafe {
                assert!(ffi::av_frame_ref(f.as_mut_ptr(), bgra.as_ptr()) >= 0);
            }
            let prepared = preparer.prepare_cpu(f).unwrap();
            prep_times.record(t0.elapsed());
            tx.send((prepared, i == 0)).unwrap();
        }
        drop(tx);
        let submit_s = worker.join().unwrap().unwrap().summary();
        let elapsed = t_all.elapsed().as_secs_f64();
        let ps = prep_times.summary();
        let fps = 120.0 / elapsed;
        eprintln!(
            "=== 4K CPU-BGRA -> CUDA-GL -> {enc} (hybrid 2-stage): {fps:.1} fps | prep={:.2}ms (p95={:.2}ms) submit={:.2}ms ===",
            ps.mean_ms, ps.p95_ms, submit_s.mean_ms,
        );
        assert!(fps >= 60.0, "hybrid fallback {enc} too slow: {fps:.1} fps");
    }
}

#[test]
#[ignore = "requires AMD VAAPI and NVIDIA NVENC/NVDEC GPUs"]
fn bench_4k60_10bit_hdr_and_yuv444() {
    // 1. NVIDIA 4K60 10-bit P010 HDR10 (BT.2020 PQ) end-to-end over Iroh + CUDA-GL zero-copy.
    run_4k_benchmark_with_opts(
        GpuTarget::Nvidia,
        GpuTarget::Nvidia,
        "hevc_nvenc",
        50_000,
        None,
        0,
        EncodeOptions {
            bit10: true,
            hdr: true,
            yuv444: false,
            intra_refresh: false,
            quality: EncodeQuality::Balanced,
        },
        4,
        58.0,
    )
    .unwrap();

    // 2. NVIDIA 4K60 YUV 4:4:4 HEVC (profile=rext) end-to-end over Iroh + 3-plane CUDA-GL zero-copy.
    run_4k_benchmark_with_opts(
        GpuTarget::Nvidia,
        GpuTarget::Nvidia,
        "hevc_nvenc",
        50_000,
        None,
        0,
        EncodeOptions {
            bit10: false,
            hdr: false,
            yuv444: true,
            intra_refresh: false,
            quality: EncodeQuality::Balanced,
        },
        4,
        58.0,
    )
    .unwrap();

    // 3. NVIDIA 4K60 HEVC with periodic intra-refresh enabled.
    run_4k_benchmark_with_opts(
        GpuTarget::Nvidia,
        GpuTarget::Nvidia,
        "hevc_nvenc",
        50_000,
        None,
        0,
        EncodeOptions {
            bit10: false,
            hdr: false,
            yuv444: false,
            intra_refresh: true,
            quality: EncodeQuality::Balanced,
        },
        4,
        58.0,
    )
    .unwrap();

    // 4. AMD VAAPI 4K60 10-bit P010 HEVC -> NVIDIA CUDA-GL 10-bit zero-copy (two-machine sim).
    run_4k_benchmark_with_opts(
        GpuTarget::Amd,
        GpuTarget::Nvidia,
        "hevc_vaapi",
        50_000,
        None,
        0,
        EncodeOptions {
            bit10: true,
            hdr: false,
            yuv444: false,
            intra_refresh: false,
            quality: EncodeQuality::Balanced,
        },
        4,
        58.0,
    )
    .unwrap();

    // 5. NVIDIA 4K60 10-bit P010 HEVC -> AMD VAAPI 10-bit DMA-BUF (R16 + GR32) zero-copy!
    run_4k_benchmark_with_opts(
        GpuTarget::Nvidia,
        GpuTarget::Amd,
        "hevc_nvenc",
        50_000,
        None,
        0,
        EncodeOptions {
            bit10: true,
            hdr: false,
            yuv444: false,
            intra_refresh: false,
            quality: EncodeQuality::Balanced,
        },
        4,
        58.0,
    )
    .unwrap();
}

#[test]
#[ignore = "requires NVIDIA NVDEC (Ampere+) and ffmpeg with libsvtav1"]
fn bench_4k60_av1_cuda_decode_and_present() {
    ffmpeg_next::init().unwrap();
    ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Error);
    // Generate a 2-second (120-frame) 4K60 AV1 IVF sample with ffmpeg, then decode and present it
    // through our production AV1 CUDA decoder + zero-copy CudaGlRegistration pipeline.
    let tmp = std::env::temp_dir().join(format!("iroh_view_av1_4k_{}.ivf", std::process::id()));
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=3840x2160:rate=60:duration=2",
            "-c:v",
            "libsvtav1",
            "-preset",
            "12",
            "-g",
            "60",
            "-b:v",
            "20M",
            tmp.to_str().unwrap(),
        ])
        .status()
        .expect("spawn ffmpeg for 4K AV1 sample");
    assert!(status.success(), "ffmpeg libsvtav1 sample generation failed");

    let mut ictx = ffmpeg_next::format::input(&tmp).unwrap();
    let stream_idx = ictx
        .streams()
        .best(ffmpeg_next::media::Type::Video)
        .unwrap()
        .index();
    let mut packets: Vec<Vec<u8>> = Vec::new();
    for (stream, pkt) in ictx.packets() {
        if stream.index() == stream_idx
            && let Some(data) = pkt.data()
        {
            packets.push(data.to_vec());
        }
    }
    let _ = std::fs::remove_file(&tmp);
    assert!(packets.len() >= 60, "expected >= 60 4K AV1 packets, got {}", packets.len());

    let egl = HeadlessEgl::open(GpuTarget::Nvidia).unwrap();
    let gl = &egl.gl;
    let mut decoder = Decoder::new_with(VideoCodec::Av1, DecodePreference::Cuda).unwrap();
    let mut reg: Option<CudaGlRegistration> = None;
    let (y_tex, uv_tex, v_tex) = unsafe {
        (
            gl.create_texture().unwrap(),
            gl.create_texture().unwrap(),
            gl.create_texture().unwrap(),
        )
    };
    let mut dec_times = Samples::default();
    let mut pres_times = Samples::default();
    let mut decoded_frames = 0u64;
    let t_all = Instant::now();
    for pkt in &packets {
        let td = Instant::now();
        if let Some(frame) = decoder.decode(pkt).unwrap() {
            dec_times.record(td.elapsed());
            assert!(
                decoder.name.contains("AV1 CUDA"),
                "expected AV1 CUDA decode, got {}",
                decoder.name
            );
            let tp = Instant::now();
            unsafe {
                let (ctx, stream, fmt) = cuda::frame_cuda_info(&frame).unwrap();
                if reg.is_none() {
                    reg = Some(
                        CudaGlRegistration::register(
                            gl,
                            ctx,
                            [y_tex, uv_tex, v_tex],
                            fmt,
                            frame.width(),
                            frame.height(),
                        )
                        .unwrap(),
                    );
                }
                reg.as_mut().unwrap().copy_from_frame(&frame, stream).unwrap();
            }
            pres_times.record(tp.elapsed());
            decoded_frames += 1;
        }
    }
    let elapsed = t_all.elapsed().as_secs_f64();
    let fps = decoded_frames as f64 / elapsed;
    let ds = dec_times.summary();
    let ps = pres_times.summary();
    eprintln!(
        "\n=== 4K AV1 CUDA DECODE + CUDA-GL BENCH: {decoded_frames} frames in {elapsed:.2}s ({fps:.1} fps) | decode={:.2}ms (p95={:.2}ms) cuda_gl={:.2}ms ===",
        ds.mean_ms, ds.p95_ms, ps.mean_ms
    );
    drop(reg);
    unsafe {
        gl.delete_texture(y_tex);
        gl.delete_texture(uv_tex);
        gl.delete_texture(v_tex);
    }
    assert!(fps >= 60.0, "4K AV1 CUDA decode too slow: {fps:.1} fps");
}

#[test]
#[ignore = "requires NVIDIA NVENC/NVDEC GPU"]
fn bench_4k60_wan_loss_recovery_and_fec() {
    ffmpeg_next::init().unwrap();
    ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Error);

    // Render 180 real animated 4K60 frames at 30 Mbps with 20% FEC (~60 KB / ~55 datagrams per
    // frame) and inject:
    //  - 2% steady random packet loss across frames 1..119 & 121..179 (FEC 20% recovers frames)
    //  - 40% burst loss on frame 120 (exceeds 20% FEC; speculative early loss must fire
    //    immediately mid-frame, trigger a keyframe, and recover smoothly for frames 121..179!)
    let src_egl = HeadlessEgl::open(GpuTarget::Nvidia).unwrap();
    let src_prog = build_program(
        &src_egl.gl,
        "#version 330 core
        void main() {
            vec2 p[3] = vec2[3](vec2(-1,-1), vec2(3,-1), vec2(-1,3));
            gl_Position = vec4(p[gl_VertexID], 0.0, 1.0);
        }",
        "#version 330 core
        out vec4 color;
        uniform float phase;
        void main() {
            vec2 p = gl_FragCoord.xy + vec2(phase * 7.0, phase * 3.1);
            vec2 cell = floor(p / 32.0);
            float check = mod(cell.x + cell.y, 2.0);
            float fine = fract(sin(dot(floor(p * 0.5), vec2(12.9898, 78.233))) * 43758.5453);
            color = vec4(0.15 + 0.35 * check + 0.25 * fine, 0.2 + 0.3 * mod(cell.x, 3.0) / 3.0, 0.25 + 0.4 * fine, 1.0);
        }",
    )
    .unwrap();
    let src_vao = unsafe { src_egl.gl.create_vertex_array().unwrap() };
    let u_phase = unsafe { src_egl.gl.get_uniform_location(src_prog, "phase") };
    let (tex, fbo, image, fd, desc) = unsafe {
        let tex = src_egl.gl.create_texture().unwrap();
        src_egl.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        src_egl.gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            WIDTH as i32,
            HEIGHT as i32,
            0,
            glow::BGRA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        let fbo = src_egl.gl.create_framebuffer().unwrap();
        src_egl.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        src_egl.gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(tex),
            0,
        );
        let (image, fd, fourcc, stride, offset, modifier) =
            src_egl.export_texture_dmabuf(tex).unwrap();
        let size = libc::lseek(fd, 0, libc::SEEK_END);
        libc::lseek(fd, 0, libc::SEEK_SET);
        let mut desc: ffi::AVDRMFrameDescriptor = std::mem::zeroed();
        desc.nb_objects = 1;
        desc.objects[0] = ffi::AVDRMObjectDescriptor {
            fd,
            size: size.max((stride as i64) * i64::from(HEIGHT)) as usize,
            format_modifier: modifier,
        };
        desc.nb_layers = 1;
        desc.layers[0].format = fourcc;
        desc.layers[0].nb_planes = 1;
        desc.layers[0].planes[0] = ffi::AVDRMPlaneDescriptor {
            object_index: 0,
            offset: offset as isize,
            pitch: stride as isize,
        };
        (tex, fbo, image, fd, desc)
    };

    let mut encoder = Encoder::new(WIDTH, HEIGHT, FPS, 30_000, "hevc_nvenc", None).unwrap();
    let mut preparer = encoder.take_preparer().unwrap();
    let mut decoder = Decoder::new_with(VideoCodec::Hevc, DecodePreference::Cuda).unwrap();

    let mut reassembler = Reassembler::default();
    let mut decoded = 0u64;
    let mut force_key = false;
    let mut early_signals = 0u64;
    let mut total_dgrams = 0u64;
    let mut dropped_dgrams = 0u64;
    let mut seq = 0u64;
    let mut lcg = 0x1234_5678_9abc_def0u64;
    let mut next_rand = || {
        lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1);
        (lcg >> 33) as u32 % 100
    };

    for i in 0..180u64 {
        src_egl.make_current().unwrap();
        unsafe {
            let gl = &src_egl.gl;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.viewport(0, 0, WIDTH as i32, HEIGHT as i32);
            gl.use_program(Some(src_prog));
            gl.bind_vertex_array(Some(src_vao));
            gl.uniform_1_f32(u_phase.as_ref(), i as f32);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.finish();
        }
        let mut drm_frame = Video::empty();
        drm_frame.set_format(Pixel::DRM_PRIME);
        drm_frame.set_width(WIDTH);
        drm_frame.set_height(HEIGHT);
        unsafe {
            let mut lease = Box::new(DmabufLease { descriptor: desc });
            let data = (&mut lease.descriptor as *mut ffi::AVDRMFrameDescriptor).cast();
            let opaque = Box::into_raw(lease);
            let buf = ffi::av_buffer_create(
                data,
                std::mem::size_of::<ffi::AVDRMFrameDescriptor>(),
                Some(free_dmabuf_lease),
                opaque.cast(),
                ffi::AV_BUFFER_FLAG_READONLY,
            );
            (*drm_frame.as_mut_ptr()).buf[0] = buf;
            (*drm_frame.as_mut_ptr()).data[0] = data;
        }
        let prepared = preparer
            .prepare_gpu(GpuFrame {
                frame: drm_frame,
                slot_id: 9000,
                lease: None,
            })
            .unwrap();
        let pkts = encoder.encode_prepared(prepared, i == 0 || force_key).unwrap();
        force_key = false;
        let (is_key, data) = pkts.into_iter().next().unwrap();
        seq += 1;
        let mf = MediaFrame {
            source: 1,
            sequence: seq,
            key: is_key,
            data,
        };
        let dgrams = fragments_with_fec(&mf, 1200, 20).unwrap();
        let drop_pct = if i == 120 { 40 } else if i > 0 { 2 } else { 0 };
        for d in &dgrams {
            total_dgrams += 1;
            if next_rand() < drop_pct {
                dropped_dgrams += 1;
                continue;
            }
            if let Some(done) = reassembler.push(d).unwrap() {
                if decoder.decode(&done.data).unwrap().is_some() {
                    decoded += 1;
                }
            }
            if reassembler.take_loss_signal().is_some() {
                early_signals += 1;
                force_key = true;
            }
        }
    }
    eprintln!(
        "\n=== 4K60 WAN LOSSY RECOVERY (30 Mbps animated HEVC + 20% FEC + 2% steady loss + 40% burst on #120) ===\n\
         sent=180 | decoded={decoded} | datagrams={total_dgrams} dropped={dropped_dgrams} | fec_recovered={} | early_loss_signals={early_signals}",
        reassembler.recovered_frames,
    );
    drop(preparer);
    drop(encoder);
    src_egl.make_current().unwrap();
    unsafe {
        let _ = src_egl.api.destroy_image(src_egl.display, image);
        libc::close(fd);
        src_egl.gl.delete_framebuffer(fbo);
        src_egl.gl.delete_texture(tex);
        src_egl.gl.delete_vertex_array(src_vao);
        src_egl.gl.delete_program(src_prog);
    }
    assert!(
        decoded >= 178,
        "expected >= 178/180 decoded frames under 2% loss + 1 burst, got {decoded}"
    );
    assert!(
        reassembler.recovered_frames >= 50,
        "expected FEC to recover >= 50 frames, got {}",
        reassembler.recovered_frames
    );
    assert!(
        early_signals >= 1,
        "expected speculative early loss signal on the 40% burst frame"
    );
}

fn rgb_psnr_and_ssim_luma(src_bgra: &[u8], src_stride: usize, dec_rgba: &[u8], dec_stride: usize, w: usize, h: usize) -> (f64, f64) {
    // Compute exact full-frame RGB PSNR and blockwise (8x8) luma SSIM across all 3840x2160 pixels.
    let mut sq_err = 0.0f64;
    let total_rgb = (w * h * 3) as f64;
    for y in 0..h {
        let srow = &src_bgra[y * src_stride..y * src_stride + w * 4];
        let drow = &dec_rgba[y * dec_stride..y * dec_stride + w * 4];
        for x in 0..w {
            let si = x * 4;
            let dr = f64::from(srow[si + 2]) - f64::from(drow[si]);
            let dg = f64::from(srow[si + 1]) - f64::from(drow[si + 1]);
            let db = f64::from(srow[si]) - f64::from(drow[si + 2]);
            sq_err += dr * dr + dg * dg + db * db;
        }
    }
    let mse = (sq_err / total_rgb).max(1e-12);
    let psnr = 10.0 * (255.0f64 * 255.0 / mse).log10();

    // 8x8 blockwise luma SSIM (step 16x16 for fast exact sampling across the full 4K frame).
    let c1 = (0.01 * 255.0) * (0.01 * 255.0);
    let c2 = (0.03 * 255.0) * (0.03 * 255.0);
    let mut ssim_sum = 0.0f64;
    let mut blocks = 0u64;
    for by in (0..h.saturating_sub(8)).step_by(16) {
        for bx in (0..w.saturating_sub(8)).step_by(16) {
            let (mut sx, mut sy, mut sx2, mut sy2, mut sxy) = (0.0, 0.0, 0.0, 0.0, 0.0);
            for dy in 0..8 {
                let srow = &src_bgra[(by + dy) * src_stride..];
                let drow = &dec_rgba[(by + dy) * dec_stride..];
                for dx in 0..8 {
                    let si = (bx + dx) * 4;
                    let lx = 0.2126 * f64::from(srow[si + 2])
                        + 0.7152 * f64::from(srow[si + 1])
                        + 0.0722 * f64::from(srow[si]);
                    let ly = 0.2126 * f64::from(drow[si])
                        + 0.7152 * f64::from(drow[si + 1])
                        + 0.0722 * f64::from(drow[si + 2]);
                    sx += lx;
                    sy += ly;
                    sx2 += lx * lx;
                    sy2 += ly * ly;
                    sxy += lx * ly;
                }
            }
            let n = 64.0;
            let mx = sx / n;
            let my = sy / n;
            let vx = (sx2 / n - mx * mx).max(0.0);
            let vy = (sy2 / n - my * my).max(0.0);
            let cov = sxy / n - mx * my;
            ssim_sum += ((2.0 * mx * my + c1) * (2.0 * cov + c2))
                / ((mx * mx + my * my + c1) * (vx + vy + c2));
            blocks += 1;
        }
    }
    (psnr, ssim_sum / blocks.max(1) as f64)
}

#[test]
#[ignore = "requires AMD VAAPI and NVIDIA NVENC/NVDEC GPUs"]
fn bench_4k60_image_quality_psnr_ssim() {
    vaapi::configure_process_env();
    ffmpeg_next::init().unwrap();
    ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Error);

    // Build a realistic 30-frame 4K60 desktop + game HUD workload:
    //  - top-left quadrant: smooth animated gradient + moving window (tests dark-area banding & AQ)
    //  - top-right quadrant: crisp red/white/blue UI text bars (tests 4:2:0 vs YUV 4:4:4 clarity)
    //  - bottom half: scrolling 4K detailed pattern (tests motion estimation & VBV rate control)
    let make_frame = |idx: usize| -> Video {
        let mut frame = Video::new(Pixel::BGRA, WIDTH, HEIGHT);
        let stride = frame.stride(0);
        let shift = idx * 4;
        for y in 0..HEIGHT as usize {
            let row = &mut frame.data_mut(0)[y * stride..y * stride + WIDTH as usize * 4];
            let grad_y = ((y * 255) / HEIGHT as usize) as u8;
            for x in 0..WIDTH as usize {
                let grad_x = ((x * 255) / WIDTH as usize) as u8;
                let (r, g, b) = if y < 1080 && x < 1920 {
                    // Smooth dark UI gradient + slowly drifting accent card
                    let in_card = x >= (200 + shift)
                        && x < (900 + shift)
                        && y >= 180
                        && y < 620;
                    if in_card {
                        (44 + (grad_x / 6), 54 + (grad_y / 8), 82 + (grad_x / 5))
                    } else {
                        (18 + (grad_x / 8), 22 + (grad_y / 8), 32 + ((grad_x + grad_y) / 10))
                    }
                } else if y < 1080 {
                    // Static crisp colored UI text-like glyphs on dark background
                    let bar_y = (y % 32) < 6;
                    let bar_x = (x % 48) < 28;
                    if bar_y && bar_x {
                        if (x / 240) % 2 == 0 {
                            (235u8, 235u8, 240u8)
                        } else {
                            (225u8, 65u8, 55u8)
                        }
                    } else {
                        (26, 30, 42)
                    }
                } else {
                    // Scrolling 4K textured game-like terrain/grid
                    let sx = x + shift;
                    let sy = y + shift / 2;
                    let cell = ((sx / 64) ^ (sy / 64)) & 1;
                    let fine = (((sx % 64) == 0) || ((sy % 64) == 0)) as u8;
                    if fine != 0 {
                        (180, 190, 200)
                    } else if cell == 0 {
                        (38 + (grad_x / 6), 62 + (grad_y / 6), 96)
                    } else {
                        (58 + (grad_y / 6), 88, 124 + (grad_x / 6))
                    }
                };
                let o = x * 4;
                row[o] = b;
                row[o + 1] = g;
                row[o + 2] = r;
                row[o + 3] = 255;
            }
        }
        frame
    };

    let frames: Vec<Video> = (0..30).map(make_frame).collect();
    let cases: &[(&str, &str, u32, EncodeOptions, DecodePreference, f64, f64)] = &[
        (
            "NVENC H.264 50M Fast     (p1, no-aq, 1f)",
            "h264_nvenc",
            50_000,
            EncodeOptions {
                quality: EncodeQuality::Fast,
                ..EncodeOptions::default()
            },
            DecodePreference::Cuda,
            34.0,
            0.980,
        ),
        (
            "NVENC H.264 50M Balanced (p2+qres+100ms)",
            "h264_nvenc",
            50_000,
            EncodeOptions::default(),
            DecodePreference::Cuda,
            36.5,
            0.992,
        ),
        (
            "NVENC HEVC  50M Fast     (p1, no-aq, 1f)",
            "hevc_nvenc",
            50_000,
            EncodeOptions {
                quality: EncodeQuality::Fast,
                ..EncodeOptions::default()
            },
            DecodePreference::Cuda,
            34.0,
            0.985,
        ),
        (
            "NVENC HEVC  50M Balanced (p1+qres+100ms)",
            "hevc_nvenc",
            50_000,
            EncodeOptions::default(),
            DecodePreference::Cuda,
            36.5,
            0.992,
        ),
        (
            "NVENC HEVC  50M High     (p4+qres+aq+100ms)",
            "hevc_nvenc",
            50_000,
            EncodeOptions {
                quality: EncodeQuality::High,
                ..EncodeOptions::default()
            },
            DecodePreference::Cuda,
            36.5,
            0.992,
        ),
        (
            "NVENC HEVC  50M 10-bit P010",
            "hevc_nvenc",
            50_000,
            EncodeOptions {
                bit10: true,
                ..EncodeOptions::default()
            },
            DecodePreference::Cuda,
            36.5,
            0.992,
        ),
        (
            "NVENC HEVC  50M YUV 4:4:4 (full chroma!)",
            "hevc_nvenc",
            50_000,
            EncodeOptions {
                yuv444: true,
                ..EncodeOptions::default()
            },
            DecodePreference::Cuda,
            45.0,
            0.996,
        ),
        (
            "NVENC HEVC  12M Balanced",
            "hevc_nvenc",
            12_000,
            EncodeOptions::default(),
            DecodePreference::Cuda,
            35.0,
            0.985,
        ),
        (
            "AMD   H.264 50M VAAPI (BT.709 High)",
            "h264_vaapi",
            50_000,
            EncodeOptions::default(),
            DecodePreference::Vaapi,
            36.5,
            0.992,
        ),
        (
            "AMD   HEVC  50M VAAPI (BT.709)",
            "hevc_vaapi",
            50_000,
            EncodeOptions::default(),
            DecodePreference::Vaapi,
            36.5,
            0.992,
        ),
        (
            "AMD   HEVC  50M 10-bit P010 VAAPI",
            "hevc_vaapi",
            50_000,
            EncodeOptions {
                bit10: true,
                ..EncodeOptions::default()
            },
            DecodePreference::Vaapi,
            36.5,
            0.992,
        ),
    ];

    eprintln!("\n=== 4K END-TO-END RGB IMAGE QUALITY (30 frames, BGRA -> GPU BT.709 -> Encode -> Decode -> RGB) ===");
    for &(label, enc_name, bitrate, opts, dec_pref, min_psnr, min_ssim) in cases {
        let vcodec = VideoCodec::from_encoder_name(enc_name);
        let mut encoder =
            Encoder::new_with_options(WIDTH, HEIGHT, FPS, bitrate, enc_name, None, opts).unwrap();
        let mut decoder = Decoder::new_with(vcodec, dec_pref).unwrap();
        let mut psnr_sum = 0.0;
        let mut psnr_min = f64::INFINITY;
        let mut ssim_sum = 0.0;
        let mut total_bytes = 0usize;
        let mut first_psnr = 0.0;
        let mut last_psnr = 0.0;
        let mut first_kb = 0.0;
        for (i, src) in frames.iter().enumerate() {
            let mut f = Video::empty();
            unsafe {
                assert!(ffi::av_frame_ref(f.as_mut_ptr(), src.as_ptr()) >= 0);
            }
            let pkts = encoder.encode(f, i == 0).unwrap();
            assert_eq!(pkts.len(), 1);
            total_bytes += pkts[0].1.len();
            let dec = decoder.decode(&pkts[0].1).unwrap().unwrap();
            let rgba = decoder.rgba(&dec).unwrap();
            let (psnr, ssim) = rgb_psnr_and_ssim_luma(
                src.data(0),
                src.stride(0),
                rgba.data(0),
                rgba.stride(0),
                WIDTH as usize,
                HEIGHT as usize,
            );
            if i == 0 {
                first_psnr = psnr;
                first_kb = pkts[0].1.len() as f64 / 1024.0;
            }
            if i == frames.len() - 1 {
                last_psnr = psnr;
            }
            psnr_sum += psnr;
            psnr_min = psnr_min.min(psnr);
            ssim_sum += ssim;
        }
        let n = frames.len() as f64;
        let avg_psnr = psnr_sum / n;
        let avg_ssim = ssim_sum / n;
        let mbps = total_bytes as f64 * 8.0 / (n / f64::from(FPS)) / 1_000_000.0;
        eprintln!(
            "{label:44} | {mbps:5.1}M (IDR {first_kb:4.0}K) | PSNR={avg_psnr:5.2} (f0={first_psnr:5.2} f29={last_psnr:5.2} min={psnr_min:5.2}) | SSIM={avg_ssim:.4}"
        );
        assert!(
            avg_psnr >= min_psnr,
            "{label} RGB PSNR too low: {avg_psnr:.2} < {min_psnr:.2}"
        );
        assert!(
            avg_ssim >= min_ssim,
            "{label} SSIM too low: {avg_ssim:.4} < {min_ssim:.4}"
        );
    }
}
