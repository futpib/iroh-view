use crate::{audio, codec::Decoder, connection::Peer, protocol::*, x11::GlWindow};
use anyhow::{Context, Result, bail, ensure};
use glow::HasContext;
use serde::Serialize;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use x11_dl::xlib;

#[derive(Default, Serialize)]
struct Stats {
    seconds: f64,
    frames: u64,
    rendered: u64,
    audio_packets: u64,
    recovery_requests: u64,
    decode_ms_total: f64,
    sources_seen: Vec<u64>,
    decoded_sizes: HashMap<u64, [u32; 2]>,
    presentation_sizes: HashMap<u64, [u32; 2]>,
    video_bytes: u64,
    active_sources: usize,
    encoders: HashMap<u64, String>,
    capture: String,
    decoder: String,
    renderer: String,
    last_display_pixel: Vec<u8>,
    selected_path: String,
    path_rtt_ms: Option<f64>,
    host_timing: Vec<crate::metrics::HostTiming>,
    decode_timing: crate::metrics::Timing,
    upload_timing: crate::metrics::Timing,
    present_timing: crate::metrics::Timing,
    gpu_frames: u64,
    copied_frames: u64,
    presentation_drops: u64,
    fec_recovered_frames: u64,
    fec_percent: u8,
}
struct Texture {
    id: glow::Texture,
    width: u32,
    height: u32,
    chroma: glow::Texture,
    // Keep the VA surface alive until the last GL read completes; otherwise the decoder can reuse it.
    dma: Option<ffmpeg_next::frame::Video>,
    cuda: Option<crate::cuda_gl::Textures>,
    fence: Option<glow::Fence>,
    import_failed: bool,
    matrix: [f32; 9],
    offset: [f32; 3],
}
enum Upload {
    Gpu,
    Copy,
    Busy,
}
struct Canvas {
    window: GlWindow,
    program: glow::Program,
    vao: glow::VertexArray,
    textures: HashMap<u64, Texture>,
    sources: Vec<Source>,
    dirty: bool,
}

impl Canvas {
    fn new(title: &str, width: u32, height: u32) -> Result<Self> {
        let window = GlWindow::new(
            title,
            "IrohView",
            width.min(1280),
            height.min(720),
            100,
            460,
        )?;
        unsafe {
            let gl = &window.gl;
            let program = gl.create_program().map_err(anyhow::Error::msg)?;
            for (kind, text) in [
                (
                    glow::VERTEX_SHADER,
                    "#version 130\nout vec2 uv; uniform vec4 rect; void main(){ vec2 p[6]=vec2[6](vec2(0,0),vec2(1,0),vec2(0,1),vec2(0,1),vec2(1,0),vec2(1,1)); uv=p[gl_VertexID]; vec2 pos=rect.xy+uv*rect.zw; gl_Position=vec4(pos.x*2-1,1-pos.y*2,0,1); }",
                ),
                (
                    glow::FRAGMENT_SHADER,
                    "#version 130\nin vec2 uv; out vec4 color; uniform sampler2D image; uniform sampler2D chroma; uniform int yuv; uniform mat3 conversion; uniform vec3 offset; void main(){ if(yuv==0){color=texture(image,uv);}else{vec3 c=vec3(texture(image,uv).r,texture(chroma,uv).rg);color=vec4(conversion*(c-offset),1);}}",
                ),
            ] {
                let shader = gl.create_shader(kind).map_err(anyhow::Error::msg)?;
                gl.shader_source(shader, text);
                gl.compile_shader(shader);
                ensure!(
                    gl.get_shader_compile_status(shader),
                    "shader: {}",
                    gl.get_shader_info_log(shader)
                );
                gl.attach_shader(program, shader);
                gl.delete_shader(shader);
            }
            gl.link_program(program);
            ensure!(
                gl.get_program_link_status(program),
                "shader link: {}",
                gl.get_program_info_log(program)
            );
            let vao = gl.create_vertex_array().map_err(anyhow::Error::msg)?;
            Ok(Self {
                window,
                program,
                vao,
                textures: HashMap::new(),
                sources: Vec::new(),
                dirty: true,
            })
        }
    }
    fn upload(
        &mut self,
        source: u64,
        frame: &ffmpeg_next::frame::Video,
        decoder: &mut Decoder,
    ) -> Result<Upload> {
        self.window.make_current();
        unsafe {
            let gl = &self.window.gl;
            if let std::collections::hash_map::Entry::Vacant(entry) = self.textures.entry(source) {
                let id = gl.create_texture().map_err(anyhow::Error::msg)?;
                let chroma = gl.create_texture().map_err(anyhow::Error::msg)?;
                for texture in [id, chroma] {
                    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                    for param in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                        gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::LINEAR as i32);
                    }
                    for param in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                        gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::CLAMP_TO_EDGE as i32);
                    }
                }
                entry.insert(Texture {
                    id,
                    width: 0,
                    height: 0,
                    chroma,
                    dma: None,
                    cuda: None,
                    fence: None,
                    import_failed: false,
                    matrix: [
                        1.164383, 1.164383, 1.164383, 0.0, -0.391762, 2.017232, 1.596027,
                        -0.812968, 0.0,
                    ],
                    offset: [16.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0],
                });
            }
            let texture = self.textures.get_mut(&source).unwrap();
            if let Some(fence) = texture.fence {
                match gl.client_wait_sync(fence, 0, 0) {
                    glow::ALREADY_SIGNALED | glow::CONDITION_SATISFIED => {
                        gl.delete_sync(fence);
                        texture.fence = None;
                    }
                    glow::TIMEOUT_EXPIRED => return Ok(Upload::Busy),
                    error => bail!("GPU presentation fence failed: {error:#x}"),
                }
            }
            if matches!(
                frame.format(),
                ffmpeg_next::format::Pixel::VAAPI | ffmpeg_next::format::Pixel::CUDA
            ) && !texture.import_failed
                && std::env::var("IROH_VIEW_GPU_IMPORT").as_deref() != Ok("0")
            {
                let imported = (|| -> Result<Option<ffmpeg_next::frame::Video>> {
                    if frame.format() == ffmpeg_next::format::Pixel::CUDA {
                        if !texture
                            .cuda
                            .as_ref()
                            .is_some_and(|cuda| cuda.matches(frame))
                        {
                            texture.cuda = None;
                            texture.cuda = Some(crate::cuda_gl::Textures::new(
                                gl,
                                [texture.id, texture.chroma],
                                frame,
                            )?);
                        }
                        texture.cuda.as_mut().unwrap().upload(frame)?;
                        return Ok(None);
                    }
                    texture.cuda = None;
                    let egl = self
                        .window
                        .egl
                        .as_ref()
                        .context("EGL DMA-BUF presentation unavailable")?;
                    let dma = crate::graphics::export_frame(frame)?;
                    let descriptor =
                        &*(*dma.as_ptr()).data[0].cast::<ffmpeg_next::ffi::AVDRMFrameDescriptor>();
                    ensure!(
                        descriptor.nb_layers == 2
                            && descriptor.layers[0].format == u32::from_le_bytes(*b"R8  ")
                            && descriptor.layers[1].format == u32::from_le_bytes(*b"GR88"),
                        "DMA-BUF layout is not separate NV12 planes"
                    );
                    egl.import_plane(gl, &dma, 0, frame.width(), frame.height(), texture.id)?;
                    egl.import_plane(
                        gl,
                        &dma,
                        1,
                        frame.width().div_ceil(2),
                        frame.height().div_ceil(2),
                        texture.chroma,
                    )?;
                    Ok(Some(dma))
                })();
                match imported {
                    Ok(dma) => {
                        let full = (*frame.as_ptr()).color_range
                            == ffmpeg_next::ffi::AVColorRange::AVCOL_RANGE_JPEG;
                        let bt709 = (*frame.as_ptr()).colorspace
                            == ffmpeg_next::ffi::AVColorSpace::AVCOL_SPC_BT709;
                        let (y, rv, gu, gv, bu) = match (full, bt709) {
                            (false, false) => (1.164383, 1.596027, -0.391762, -0.812968, 2.017232),
                            (false, true) => (1.164383, 1.792741, -0.213249, -0.532909, 2.112402),
                            (true, false) => (1.0, 1.402, -0.344136, -0.714136, 1.772),
                            (true, true) => (1.0, 1.5748, -0.187324, -0.468124, 1.8556),
                        };
                        texture.matrix = [y, y, y, 0.0, gu, bu, rv, gv, 0.0];
                        texture.offset = [
                            if full { 0.0 } else { 16.0 / 255.0 },
                            128.0 / 255.0,
                            128.0 / 255.0,
                        ];
                        texture.dma = dma;
                        texture.width = frame.width();
                        texture.height = frame.height();
                        return Ok(Upload::Gpu);
                    }
                    Err(e) => {
                        eprintln!("GPU presentation unavailable ({e:#}); using frame copies");
                        texture.import_failed = true;
                        texture.width = 0;
                    }
                }
            }
            let had_dma = texture.dma.take().is_some();
            let had_cuda = texture.cuda.take().is_some();
            if had_dma || had_cuda {
                texture.width = 0;
            }
            let frame = decoder.rgba(frame)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture.id));
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, (frame.stride(0) / 4) as i32);
            if (texture.width, texture.height) != (frame.width(), frame.height()) {
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    frame.width() as i32,
                    frame.height() as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(frame.data(0))),
                );
                texture.width = frame.width();
                texture.height = frame.height();
            } else {
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    frame.width() as i32,
                    frame.height() as i32,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(frame.data(0))),
                );
            }
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        }
        Ok(Upload::Copy)
    }
    fn bounds(&self) -> (f32, f32, f32, f32) {
        let x = self.sources.iter().map(|s| s.x).min().unwrap_or(0) as f32;
        let y = self.sources.iter().map(|s| s.y).min().unwrap_or(0) as f32;
        let right = self
            .sources
            .iter()
            .map(|s| i64::from(s.x) + i64::from(s.width))
            .max()
            .unwrap_or(1) as f32;
        let bottom = self
            .sources
            .iter()
            .map(|s| i64::from(s.y) + i64::from(s.height))
            .max()
            .unwrap_or(1) as f32;
        (x, y, (right - x).max(1.0), (bottom - y).max(1.0))
    }
    fn viewport(&self) -> (f32, f32, f32) {
        let (_, _, width, height) = self.bounds();
        let scale = (self.window.width as f32 / width).min(self.window.height as f32 / height);
        (
            (self.window.width as f32 - width * scale) / 2.0,
            (self.window.height as f32 - height * scale) / 2.0,
            scale,
        )
    }
    fn hit(&self, x: i32, y: i32) -> Option<(u64, i32, i32)> {
        let (left, top, scale) = self.viewport();
        let (bx, by, _, _) = self.bounds();
        let x = (x as f32 - left) / scale + bx;
        let y = (y as f32 - top) / scale + by;
        self.sources
            .iter()
            .rev()
            .find(|s| {
                x >= s.x as f32
                    && y >= s.y as f32
                    && x < s.x as f32 + s.width as f32
                    && y < s.y as f32 + s.height as f32
            })
            .map(|s| (s.id, (x - s.x as f32) as i32, (y - s.y as f32) as i32))
    }
    fn draw(&mut self) {
        self.window.make_current();
        let (bx, by, _, _) = self.bounds();
        let (left, top, scale) = self.viewport();
        unsafe {
            let gl = &self.window.gl;
            gl.viewport(0, 0, self.window.width as i32, self.window.height as i32);
            gl.clear_color(0.02, 0.02, 0.02, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            for source in &self.sources {
                if let Some(texture) = self.textures.get_mut(&source.id) {
                    gl.active_texture(glow::TEXTURE0);
                    gl.bind_texture(glow::TEXTURE_2D, Some(texture.id));
                    gl.uniform_1_i32(gl.get_uniform_location(self.program, "image").as_ref(), 0);
                    gl.uniform_1_i32(
                        gl.get_uniform_location(self.program, "yuv").as_ref(),
                        i32::from(texture.dma.is_some() || texture.cuda.is_some()),
                    );
                    if texture.dma.is_some() || texture.cuda.is_some() {
                        gl.active_texture(glow::TEXTURE1);
                        gl.bind_texture(glow::TEXTURE_2D, Some(texture.chroma));
                        gl.uniform_1_i32(
                            gl.get_uniform_location(self.program, "chroma").as_ref(),
                            1,
                        );
                        gl.uniform_matrix_3_f32_slice(
                            gl.get_uniform_location(self.program, "conversion").as_ref(),
                            false,
                            &texture.matrix,
                        );
                        gl.uniform_3_f32_slice(
                            gl.get_uniform_location(self.program, "offset").as_ref(),
                            &texture.offset,
                        );
                        gl.active_texture(glow::TEXTURE0);
                    }
                    gl.uniform_4_f32(
                        gl.get_uniform_location(self.program, "rect").as_ref(),
                        (left + (source.x as f32 - bx) * scale) / self.window.width as f32,
                        (top + (source.y as f32 - by) * scale) / self.window.height as f32,
                        source.width as f32 * scale / self.window.width as f32,
                        source.height as f32 * scale / self.window.height as f32,
                    );
                    gl.draw_arrays(glow::TRIANGLES, 0, 6);
                    if texture.dma.is_some() || texture.cuda.is_some() {
                        if let Some(fence) = texture.fence.take() {
                            gl.delete_sync(fence);
                        }
                        texture.fence = Some(
                            gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0)
                                .expect("GPU completion fence"),
                        );
                    }
                }
            }
        }
        self.window.swap();
        self.dirty = false;
    }
    fn sample(&self) -> Vec<u8> {
        self.window.make_current();
        let mut pixel = vec![0; 4];
        unsafe {
            self.window.gl.read_buffer(glow::FRONT);
            self.window.gl.read_pixels(
                self.window.width as i32 / 4,
                self.window.height as i32 * 3 / 4,
                1,
                1,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut pixel)),
            );
            self.window.gl.read_buffer(glow::BACK);
        }
        pixel
    }
    fn set_sources(&mut self, sources: Vec<Source>) {
        self.window.make_current();
        if self
            .textures
            .keys()
            .any(|id| !sources.iter().any(|s| s.id == *id))
        {
            unsafe {
                self.window.gl.finish();
            }
        }
        self.textures.retain(|id, texture| {
            let keep = sources.iter().any(|s| s.id == *id);
            if !keep {
                texture.cuda = None;
                unsafe {
                    self.window.gl.delete_texture(texture.id);
                    self.window.gl.delete_texture(texture.chroma);
                    if let Some(fence) = texture.fence.take() {
                        self.window.gl.delete_sync(fence);
                    }
                }
            }
            keep
        });
        self.sources = sources;
        self.dirty = true;
    }
}
impl Drop for Canvas {
    fn drop(&mut self) {
        self.window.make_current();
        unsafe {
            self.window.gl.finish();
            for t in self.textures.values_mut() {
                t.cuda = None;
                self.window.gl.delete_texture(t.id);
                self.window.gl.delete_texture(t.chroma);
                if let Some(fence) = t.fence {
                    self.window.gl.delete_sync(fence);
                }
            }
            self.window.gl.delete_program(self.program);
            self.window.gl.delete_vertex_array(self.vao);
        }
    }
}

struct Track {
    decoder: Decoder,
    sequence: u64,
    waiting: bool,
    last_request: Instant,
}

pub async fn run(
    mut peer: Peer,
    request: StreamRequest,
    separate: bool,
    duration: Option<u64>,
    stats_path: Option<PathBuf>,
) -> Result<()> {
    write_message(&mut peer.send, &ClientMessage::Subscribe(request.clone())).await?;
    let (control_tx, control_rx) = std::sync::mpsc::sync_channel(32);
    let (media_tx, media_rx) = std::sync::mpsc::sync_channel(16);
    let (command_tx, mut command_rx) = mpsc::channel(256);
    let (source_tx, mut source_rx) = tokio::sync::watch::channel(Vec::<u64>::new());
    let conn = peer.conn.clone();
    let recovered = Arc::new(AtomicU64::new(0));
    let network_recovered = recovered.clone();
    // Each reliable stream has one persistent reader: cancellation mid-message loses framing.
    let control = tokio::spawn(async move {
        loop {
            let message: ServerMessage = match read_message(&mut peer.recv).await {
                Ok(m) => m,
                Err(e) => {
                    let _ =
                        control_tx.try_send(ServerMessage::Error(format!("connection ended: {e}")));
                    break;
                }
            };
            if let ServerMessage::Sources(sources) = &message {
                let mut ids: Vec<_> = sources.iter().map(|s| s.id).collect();
                ids.push(0);
                let _ = source_tx.send(ids);
            }
            if control_tx.try_send(message).is_err() {
                break;
            }
        }
    });
    let network = tokio::spawn(async move {
        let mut reassembler = Reassembler::default();
        let mut ids = Vec::new();
        loop {
            tokio::select! {
                changed = source_rx.changed() => { if changed.is_err() { break; } ids = source_rx.borrow_and_update().clone(); reassembler.retain_sources(&ids); }
                packet = conn.read_datagram() => {
                    let Ok(packet) = packet else { break };
                    if packet.len() < HEADER { continue; }
                    let id = u64::from_be_bytes(packet[4..12].try_into().unwrap());
                    if !ids.contains(&id) { continue; }
                    match reassembler.push(&packet) { Ok(Some(frame)) => { network_recovered.store(reassembler.recovered_frames, Ordering::Relaxed); let _ = media_tx.try_send(frame); }, Err(e) if std::env::var_os("IROH_VIEW_TRACE").is_some() => { eprintln!("reassembly: {e:#}"); }, _ => () }
                }
            }
        }
    });
    let writer = tokio::spawn(async move {
        while let Some(message) = command_rx.recv().await {
            if write_message(&mut peer.send, &message).await.is_err() {
                break;
            }
        }
    });
    let result = tokio::task::block_in_place(|| {
        ui(
            control_rx, media_rx, command_tx, &request, separate, duration,
        )
    });
    let path = peer.conn.paths().iter().find(|p| p.is_selected()).map(|p| {
        (
            if p.is_ip() {
                "direct"
            } else if p.is_relay() {
                "relay"
            } else {
                "custom"
            }
            .to_owned(),
            p.rtt().as_secs_f64() * 1000.0,
        )
    });
    peer.conn.close(0u32.into(), b"viewer closed");
    peer.endpoint.close().await;
    control.abort();
    network.abort();
    writer.abort();
    let mut stats = result?;
    stats.fec_recovered_frames = recovered.load(Ordering::Relaxed);
    if let Some((kind, rtt)) = path {
        stats.selected_path = kind;
        stats.path_rtt_ms = Some(rtt);
    }
    let json = serde_json::to_string_pretty(&stats)?;
    if let Some(path) = stats_path {
        std::fs::write(path, &json)?;
    }
    eprintln!("{json}");
    Ok(())
}

fn ui(
    control: std::sync::mpsc::Receiver<ServerMessage>,
    media: std::sync::mpsc::Receiver<MediaFrame>,
    commands: mpsc::Sender<ClientMessage>,
    request: &StreamRequest,
    separate: bool,
    duration: Option<u64>,
) -> Result<Stats> {
    let mut stats = Stats {
        decoder: "FFmpeg H264 software; RGBA upload".into(),
        fec_percent: request.fec,
        ..Stats::default()
    };
    let mut canvases: HashMap<u64, Canvas> = HashMap::new();
    let mut tracks: HashMap<u64, Track> = HashMap::new();
    let mut sources: Vec<Source> = Vec::new();
    let mut decode_time = crate::metrics::Samples::default();
    let mut upload_time = crate::metrics::Samples::default();
    let mut present_time = crate::metrics::Samples::default();
    let mut focused = None;
    let start = Instant::now();
    let mut last_frame = Instant::now();
    let (audio_tx, audio_rx) = std::sync::mpsc::sync_channel::<MediaFrame>(4);
    let audio = if request.audio {
        Some(std::thread::spawn(move || -> Result<()> {
            let mut playback = audio::Playback::new()?;
            while let Ok(frame) = audio_rx.recv() {
                playback.play(&frame)?;
            }
            Ok(())
        }))
    } else {
        None
    };
    'ui: loop {
        if duration.is_some_and(|s| start.elapsed().as_secs() >= s) {
            break;
        }
        for message in control.try_iter() {
            match message {
                ServerMessage::Performance(timing) => stats.host_timing = timing,
                ServerMessage::Error(e) => bail!(e),
                ServerMessage::Encoder {
                    source,
                    name,
                    capture,
                    qp,
                    adaptive_bitrate,
                    fec,
                } => {
                    ensure!(
                        qp == request.qp,
                        "server did not select the requested quantizer mode; update the host"
                    );
                    ensure!(
                        !request.adaptive_bitrate || adaptive_bitrate,
                        "host does not support adaptive bitrate; update the host"
                    );
                    ensure!(
                        fec == request.fec,
                        "host did not select the requested FEC; update the host"
                    );
                    stats.encoders.insert(source, name);
                    stats.capture = capture;
                }
                ServerMessage::Sources(selected) => {
                    ensure!(selected.len() <= MAX_SOURCES, "too many sources");
                    for s in &selected {
                        ensure!(
                            s.width >= 2
                                && s.height >= 2
                                && u64::from(s.width) * u64::from(s.height) <= 33_177_600,
                            "invalid source dimensions"
                        );
                    }
                    tracks.retain(|id, _| selected.iter().any(|s| s.id == *id));
                    if separate {
                        canvases.retain(|id, _| selected.iter().any(|s| s.id == *id));
                    }
                    for source in &selected {
                        if !stats.sources_seen.contains(&source.id) {
                            stats.sources_seen.push(source.id);
                        }
                        let id = if separate { source.id } else { 0 };
                        if let std::collections::hash_map::Entry::Vacant(entry) = canvases.entry(id)
                        {
                            let canvas = Canvas::new(
                                if separate { &source.title } else { "IrohView" },
                                if separate { source.width } else { 1280 },
                                if separate { source.height } else { 720 },
                            )?;
                            stats.renderer = unsafe {
                                format!(
                                    "{} ({})",
                                    canvas.window.gl.get_parameter_string(glow::RENDERER),
                                    canvas.window.gl.get_parameter_string(glow::VENDOR),
                                )
                            };
                            entry.insert(canvas);
                        }
                    }
                    sources = selected;
                    for (id, canvas) in &mut canvases {
                        canvas.set_sources(
                            sources
                                .iter()
                                .filter(|s| !separate || s.id == *id)
                                .cloned()
                                .collect(),
                        );
                    }
                }
            }
        }
        let batch_start = Instant::now();
        for _ in 0..32 {
            if batch_start.elapsed() >= Duration::from_millis(4) {
                break;
            }
            let Ok(frame) = media.try_recv() else {
                break;
            };
            if frame.source == 0 {
                stats.audio_packets += 1;
                let _ = audio_tx.try_send(frame);
                continue;
            }
            if !sources.iter().any(|s| s.id == frame.source) {
                continue;
            }
            let track = match tracks.entry(frame.source) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => e.insert(Track {
                    decoder: Decoder::new(&stats.renderer)?,
                    sequence: 0,
                    waiting: true,
                    last_request: Instant::now() - Duration::from_secs(1),
                }),
            };
            if frame.sequence != track.sequence + 1 {
                track.waiting = true;
            }
            track.sequence = frame.sequence;
            if frame.key {
                track.waiting = false;
            }
            if track.waiting {
                if track.last_request.elapsed() > Duration::from_millis(100) {
                    let _ = commands.try_send(ClientMessage::Keyframe(frame.source));
                    track.last_request = Instant::now();
                    stats.recovery_requests += 1;
                }
                continue;
            }
            let decode_start = Instant::now();
            stats.video_bytes += frame.data.len() as u64;
            let decoded = match track.decoder.decode(&frame.data) {
                Ok(f) => f,
                Err(_) => {
                    track.waiting = true;
                    continue;
                }
            };
            stats.decoder = track.decoder.name.clone();
            stats.decode_ms_total += decode_start.elapsed().as_secs_f64() * 1000.0;
            decode_time.record(decode_start.elapsed());
            if let Some(decoded) = decoded {
                stats
                    .decoded_sizes
                    .insert(frame.source, [decoded.width(), decoded.height()]);
                let id = if separate { frame.source } else { 0 };
                if let Some(canvas) = canvases.get_mut(&id) {
                    let upload_start = Instant::now();
                    let uploaded = canvas.upload(frame.source, &decoded, &mut track.decoder)?;
                    match uploaded {
                        Upload::Gpu => stats.gpu_frames += 1,
                        Upload::Copy => stats.copied_frames += 1,
                        Upload::Busy => stats.presentation_drops += 1,
                    }
                    upload_time.record(upload_start.elapsed());
                    canvas.dirty |= !matches!(uploaded, Upload::Busy);
                    stats.frames += 1;
                    last_frame = Instant::now();
                }
            }
        }
        for canvas in canvases.values_mut() {
            for mut event in canvas.window.events() {
                let kind = event.get_type();
                if kind == xlib::ClientMessage {
                    break 'ui;
                }
                if kind == xlib::Expose || kind == xlib::ConfigureNotify {
                    canvas.dirty = true;
                }
                if !request.input {
                    continue;
                }
                let input = unsafe {
                    match kind {
                        xlib::MotionNotify => {
                            canvas
                                .hit(event.motion.x, event.motion.y)
                                .map(|(source, x, y)| {
                                    focused = Some(source);
                                    Input::Motion { source, x, y }
                                })
                        }
                        xlib::ButtonPress | xlib::ButtonRelease => canvas
                            .hit(event.button.x, event.button.y)
                            .map(|(source, x, y)| {
                                focused = Some(source);
                                let _ = commands.try_send(ClientMessage::Input(Input::Motion {
                                    source,
                                    x,
                                    y,
                                }));
                                Input::Button {
                                    source,
                                    button: event.button.button,
                                    down: kind == xlib::ButtonPress,
                                }
                            }),
                        xlib::KeyPress | xlib::KeyRelease => focused
                            .filter(|id| canvas.sources.iter().any(|s| s.id == *id))
                            .or_else(|| canvas.sources.first().map(|s| s.id))
                            .map(|source| Input::Key {
                                source,
                                keysym: (canvas.window.display.x.XLookupKeysym)(&mut event.key, 0),
                                down: kind == xlib::KeyPress,
                            }),
                        xlib::FocusOut => Some(Input::ReleaseAll),
                        _ => None,
                    }
                };
                if let Some(input) = input {
                    ensure!(
                        commands.try_send(ClientMessage::Input(input)).is_ok(),
                        "input channel unavailable"
                    );
                }
            }
            if canvas.dirty {
                let present_start = Instant::now();
                canvas.draw();
                present_time.record(present_start.elapsed());
                stats.rendered += 1;
            }
        }
        ensure!(
            last_frame.elapsed() < Duration::from_secs(30) || sources.is_empty(),
            "no video received for 30 seconds"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    if let Some(canvas) = canvases.values().next() {
        stats.last_display_pixel = canvas.sample();
    }
    stats.presentation_sizes = canvases
        .iter()
        .map(|(id, canvas)| (*id, [canvas.window.width, canvas.window.height]))
        .collect();
    let _ = commands.try_send(ClientMessage::Input(Input::ReleaseAll));
    drop(audio_tx);
    if let Some(audio) = audio {
        audio
            .join()
            .map_err(|_| anyhow::anyhow!("audio thread panicked"))??;
    }
    stats.seconds = start.elapsed().as_secs_f64();
    stats.decode_timing = decode_time.summary();
    stats.upload_timing = upload_time.summary();
    stats.present_timing = present_time.summary();
    stats.active_sources = sources.len();
    Ok(stats)
}
