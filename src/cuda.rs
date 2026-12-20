use crate::capture_gpu::X11PixmapKeepAlive;
use anyhow::{Context, Result, bail, ensure};
use ffmpeg_next as ff;
use glow::HasContext;
use khronos_egl as egl;
use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
    ptr,
    sync::OnceLock,
};
use x11_dl::{glx, xlib};

pub type CuResult = c_int;
pub type CuContext = *mut c_void;
pub type CuStream = *mut c_void;
pub type CuArray = *mut c_void;
pub type CuGraphicsResource = *mut c_void;
pub type CuDevicePtr = u64;

const CUDA_SUCCESS: CuResult = 0;
const CU_MEMORYTYPE_DEVICE: c_uint = 2;
const CU_MEMORYTYPE_ARRAY: c_uint = 3;
const CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY: c_uint = 1;
const CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD: c_uint = 2;
const GL_TEXTURE_2D: c_uint = 0x0DE1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceFormat {
    Nv12,
    P010,
    Yuv444p,
}

impl SurfaceFormat {
    pub fn sw_pixel(self) -> ff::format::Pixel {
        match self {
            Self::Nv12 => ff::format::Pixel::NV12,
            Self::P010 => ff::format::Pixel::P010LE,
            Self::Yuv444p => ff::format::Pixel::YUV444P,
        }
    }

    pub fn from_sw_pixel(pixel: ff::format::Pixel) -> Self {
        match pixel {
            ff::format::Pixel::P010LE | ff::format::Pixel::P010BE => Self::P010,
            ff::format::Pixel::YUV444P => Self::Yuv444p,
            _ => Self::Nv12,
        }
    }

    pub fn plane_count(self) -> usize {
        match self {
            Self::Nv12 | Self::P010 => 2,
            Self::Yuv444p => 3,
        }
    }

    pub fn plane_dims(self, width: u32, height: u32, plane: usize) -> (u32, u32, usize) {
        match self {
            Self::Nv12 => {
                if plane == 0 {
                    (width, height, width as usize)
                } else {
                    (width.div_ceil(2), height.div_ceil(2), width as usize)
                }
            }
            Self::P010 => {
                // P010LE: 16-bit per sample (upper 10 bits); UV plane is interleaved 16-bit U,V pairs.
                if plane == 0 {
                    (width, height, width as usize * 2)
                } else {
                    (width.div_ceil(2), height.div_ceil(2), width as usize * 2)
                }
            }
            Self::Yuv444p => (width, height, width as usize),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CudaMemcpy2D {
    pub src_x_in_bytes: usize,
    pub src_y: usize,
    pub src_memory_type: c_uint,
    pub src_host: *const c_void,
    pub src_device: CuDevicePtr,
    pub src_array: CuArray,
    pub src_pitch: usize,

    pub dst_x_in_bytes: usize,
    pub dst_y: usize,
    pub dst_memory_type: c_uint,
    pub dst_host: *mut c_void,
    pub dst_device: CuDevicePtr,
    pub dst_array: CuArray,
    pub dst_pitch: usize,

    pub width_in_bytes: usize,
    pub height: usize,
}

impl Default for CudaMemcpy2D {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// Exact C ABI layout of FFmpeg's `AVCUDADeviceContext` (`libavutil/hwcontext_cuda.h`).
#[repr(C)]
pub struct AvCudaDeviceContext {
    pub cuda_ctx: CuContext,
    pub stream: CuStream,
    pub internal: *mut c_void,
}

pub const AV_CUDA_USE_PRIMARY_CONTEXT: c_int = 1 << 0;

pub struct CudaApi {
    _lib: *mut c_void,
    pub cu_init: unsafe extern "C" fn(c_uint) -> CuResult,
    pub cu_ctx_push_current: unsafe extern "C" fn(CuContext) -> CuResult,
    pub cu_ctx_pop_current: unsafe extern "C" fn(*mut CuContext) -> CuResult,
    pub cu_graphics_gl_register_image:
        unsafe extern "C" fn(*mut CuGraphicsResource, c_uint, c_uint, c_uint) -> CuResult,
    pub cu_graphics_unregister_resource: unsafe extern "C" fn(CuGraphicsResource) -> CuResult,
    pub cu_graphics_map_resources:
        unsafe extern "C" fn(c_uint, *mut CuGraphicsResource, CuStream) -> CuResult,
    pub cu_graphics_unmap_resources:
        unsafe extern "C" fn(c_uint, *mut CuGraphicsResource, CuStream) -> CuResult,
    pub cu_graphics_sub_resource_get_mapped_array:
        unsafe extern "C" fn(*mut CuArray, CuGraphicsResource, c_uint, c_uint) -> CuResult,
    pub cu_memcpy_2d_async: unsafe extern "C" fn(*const CudaMemcpy2D, CuStream) -> CuResult,
}

unsafe impl Send for CudaApi {}
unsafe impl Sync for CudaApi {}

impl CudaApi {
    pub fn load() -> Result<&'static Self> {
        static API: OnceLock<Option<CudaApi>> = OnceLock::new();
        API.get_or_init(|| unsafe {
            let lib = libc::dlopen(c"libcuda.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if lib.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal) => {{
                    let ptr = libc::dlsym(lib, $name.as_ptr());
                    if ptr.is_null() {
                        libc::dlclose(lib);
                        return None;
                    }
                    std::mem::transmute(ptr)
                }};
            }
            let api = CudaApi {
                _lib: lib,
                cu_init: sym!(c"cuInit"),
                cu_ctx_push_current: sym!(c"cuCtxPushCurrent_v2"),
                cu_ctx_pop_current: sym!(c"cuCtxPopCurrent_v2"),
                cu_graphics_gl_register_image: sym!(c"cuGraphicsGLRegisterImage"),
                cu_graphics_unregister_resource: sym!(c"cuGraphicsUnregisterResource"),
                cu_graphics_map_resources: sym!(c"cuGraphicsMapResources"),
                cu_graphics_unmap_resources: sym!(c"cuGraphicsUnmapResources"),
                cu_graphics_sub_resource_get_mapped_array: sym!(
                    c"cuGraphicsSubResourceGetMappedArray"
                ),
                cu_memcpy_2d_async: sym!(c"cuMemcpy2DAsync_v2"),
            };
            if (api.cu_init)(0) != CUDA_SUCCESS {
                libc::dlclose(lib);
                return None;
            }
            Some(api)
        })
        .as_ref()
        .context("libcuda.so.1 unavailable")
    }
}

fn cu_check(err: CuResult, op: &str) -> Result<()> {
    if err != CUDA_SUCCESS {
        bail!("CUDA {op} failed with error {err}");
    }
    Ok(())
}

/// Extract `(CUcontext, CUstream)` from an FFmpeg `AVHWDeviceContext` buffer ref.
pub unsafe fn device_cuda_context(
    device_ref: *mut ff::ffi::AVBufferRef,
) -> Result<(CuContext, CuStream)> {
    ensure!(!device_ref.is_null(), "missing CUDA device context");
    unsafe {
        let dev_ctx = (*device_ref).data.cast::<ff::ffi::AVHWDeviceContext>();
        ensure!(
            !dev_ctx.is_null()
                && (*dev_ctx).type_ == ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            "not a CUDA hardware device context"
        );
        let hwctx = (*dev_ctx).hwctx.cast::<AvCudaDeviceContext>();
        ensure!(!hwctx.is_null(), "missing AVCUDADeviceContext");
        Ok(((*hwctx).cuda_ctx, (*hwctx).stream))
    }
}

/// Extract `(CUcontext, CUstream, SurfaceFormat)` from a decoded `AV_PIX_FMT_CUDA` `AVFrame`.
pub unsafe fn frame_cuda_info(
    frame: &ff::frame::Video,
) -> Result<(CuContext, CuStream, SurfaceFormat)> {
    unsafe {
        let frames_ref = (*frame.as_ptr()).hw_frames_ctx;
        ensure!(!frames_ref.is_null(), "CUDA frame has no hw_frames_ctx");
        let frames_ctx = (*frames_ref).data.cast::<ff::ffi::AVHWFramesContext>();
        ensure!(!frames_ctx.is_null(), "missing AVHWFramesContext");
        let sw_fmt = ff::format::Pixel::from((*frames_ctx).sw_format);
        let (ctx, stream) = device_cuda_context((*frames_ctx).device_ref)?;
        Ok((ctx, stream, SurfaceFormat::from_sw_pixel(sw_fmt)))
    }
}

// GLX_EXT_texture_from_pixmap & GLX_ARB_create_context constants.
const GLX_BIND_TO_TEXTURE_RGB_EXT: c_int = 0x20D0;
const GLX_BIND_TO_TEXTURE_RGBA_EXT: c_int = 0x20D1;
const GLX_BIND_TO_TEXTURE_TARGETS_EXT: c_int = 0x20D3;
const GLX_Y_INVERTED_EXT: c_int = 0x20D4;
const GLX_TEXTURE_FORMAT_EXT: c_int = 0x20D5;
const GLX_TEXTURE_TARGET_EXT: c_int = 0x20D6;
const GLX_MIPMAP_TEXTURE_EXT: c_int = 0x20D7;
const GLX_TEXTURE_FORMAT_RGB_EXT: c_int = 0x20D9;
const GLX_TEXTURE_FORMAT_RGBA_EXT: c_int = 0x20DA;
const GLX_TEXTURE_2D_BIT_EXT: c_int = 0x0000_0002;
const GLX_TEXTURE_2D_EXT: c_int = 0x20DC;
const GLX_FRONT_LEFT_EXT: c_int = 0x20DE;
const GLX_PBUFFER_WIDTH: c_int = 0x8041;
const GLX_PBUFFER_HEIGHT: c_int = 0x8040;
const GLX_CONTEXT_MAJOR_VERSION_ARB: c_int = 0x2091;
const GLX_CONTEXT_MINOR_VERSION_ARB: c_int = 0x2092;
const GLX_CONTEXT_PROFILE_MASK_ARB: c_int = 0x9126;
const GLX_CONTEXT_CORE_PROFILE_BIT_ARB: c_int = 0x0000_0001;

type GlxBindTexImageExtFn =
    unsafe extern "C" fn(*mut xlib::Display, libc::c_ulong, c_int, *const c_int);
type GlxReleaseTexImageExtFn = unsafe extern "C" fn(*mut xlib::Display, libc::c_ulong, c_int);
type GlxCreateContextAttribsArbFn = unsafe extern "C" fn(
    *mut xlib::Display,
    glx::GLXFBConfig,
    glx::GLXContext,
    c_int,
    *const c_int,
) -> glx::GLXContext;

/// Map `GLX_Y_INVERTED_EXT` to the vertex shader `y_flip` uniform.
///
/// `VERT_FS_TRI` writes FBO row 0 (top of the output video frame) at `uv.y = 0.0`.
/// When `GLX_Y_INVERTED_EXT` is true (`t = 0.0` is the top of the X11 pixmap, NVIDIA's default),
/// no flip is needed (`0.0`). When false (`t = 1.0` is the top), we sample `1.0 - uv.y` (`1.0`).
pub(crate) fn glx_tfp_y_flip(y_inverted: bool) -> f32 {
    if y_inverted { 0.0 } else { 1.0 }
}

struct TfpConfig {
    fbconfig: glx::GLXFBConfig,
    y_inverted: Option<bool>,
}

struct TfpPixmapEntry {
    glx_pixmap: libc::c_ulong,
    y_inverted: bool,
    // Must be dropped ONLY AFTER `glXDestroyPixmap` + `XSync` so `XFreePixmap` never races ahead.
    _keep_alive: X11PixmapKeepAlive,
}

enum GlBackend {
    HeadlessEgl {
        egl_api: &'static egl::DynamicInstance<egl::EGL1_5>,
        egl_display: egl::Display,
        egl_context: egl::Context,
        bind_egl_image: unsafe extern "system" fn(u32, *const c_void),
        dmabuf_cache: HashMap<u64, egl::Image>,
    },
    X11Glx {
        xlib: xlib::Xlib,
        glx: glx::Glx,
        display: *mut xlib::Display,
        pbuffer: libc::c_ulong,
        context: glx::GLXContext,
        bind_tex_image: GlxBindTexImageExtFn,
        release_tex_image: GlxReleaseTexImageExtFn,
        fbconfig_24: Option<TfpConfig>,
        fbconfig_32: Option<TfpConfig>,
        tfp_cache: HashMap<u64, TfpPixmapEntry>,
    },
}

impl GlBackend {
    fn make_current(&self) -> Result<()> {
        match self {
            Self::HeadlessEgl {
                egl_api,
                egl_display,
                egl_context,
                ..
            } => Ok(egl_api.make_current(*egl_display, None, None, Some(*egl_context))?),
            Self::X11Glx {
                glx,
                display,
                pbuffer,
                context,
                ..
            } => unsafe {
                ensure!(
                    (glx.glXMakeContextCurrent)(*display, *pbuffer, *pbuffer, *context) != 0,
                    "glXMakeContextCurrent failed"
                );
                Ok(())
            },
        }
    }

    fn destroy(&mut self) {
        match self {
            Self::HeadlessEgl {
                egl_api,
                egl_display,
                egl_context,
                dmabuf_cache,
                ..
            } => {
                for (_, img) in dmabuf_cache.drain() {
                    let _ = egl_api.destroy_image(*egl_display, img);
                }
                let _ = egl_api.make_current(*egl_display, None, None, None);
                let _ = egl_api.destroy_context(*egl_display, *egl_context);
            }
            Self::X11Glx {
                xlib,
                glx,
                display,
                pbuffer,
                context,
                tfp_cache,
                ..
            } => unsafe {
                // Keep `_keep_alive` alive until `glXDestroyPixmap` + `XSync` completes on Xorg.
                let entries: Vec<TfpPixmapEntry> = tfp_cache.drain().map(|(_, e)| e).collect();
                for entry in &entries {
                    (glx.glXDestroyPixmap)(*display, entry.glx_pixmap);
                }
                if !entries.is_empty() {
                    (xlib.XSync)(*display, 0);
                }
                drop(entries);
                let _ = (glx.glXMakeContextCurrent)(*display, 0, 0, ptr::null_mut());
                if !context.is_null() {
                    (glx.glXDestroyContext)(*display, *context);
                    *context = ptr::null_mut();
                }
                if *pbuffer != 0 {
                    (glx.glXDestroyPbuffer)(*display, *pbuffer);
                    *pbuffer = 0;
                }
                if !display.is_null() {
                    let _xext = crate::x11::lock_xext();
                    (xlib.XCloseDisplay)(*display);
                    *display = ptr::null_mut();
                }
            },
        }
    }
}

/// NVIDIA OpenGL (headless EGL or X11 GLX TFP) + GLSL BGRA -> NV12/P010/YUV444P -> CUDA
/// converter.
pub struct CudaGlConverter {
    cuda: &'static CudaApi,
    cuda_ctx: CuContext,
    cuda_stream: CuStream,
    backend: GlBackend,
    gl: glow::Context,
    width: u32,
    height: u32,
    format: SurfaceFormat,
    prog_y: glow::Program,
    prog_uv: glow::Program,
    prog_v: Option<glow::Program>,
    y_flip_locs: [Option<glow::UniformLocation>; 3],
    vao: glow::VertexArray,
    fbos: [Option<glow::Framebuffer>; 3],
    texs: [Option<glow::Texture>; 3],
    tex_src_cpu: glow::Texture,
    tex_src_dmabuf: glow::Texture,
    cpu_tex_allocated: bool,
    cuda_res: [CuGraphicsResource; 3],
}

// SAFETY: `CudaGlConverter` is owned exclusively by a single thread at a time and activates its
// own EGL/GLX context and CUDA context before any GL/CUDA call.
unsafe impl Send for CudaGlConverter {}

const VERT_FS_TRI: &str = "#version 330 core
uniform float y_flip;
out vec2 uv;
void main() {
    vec2 pos[3] = vec2[3](vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    gl_Position = vec4(pos[gl_VertexID], 0.0, 1.0);
    vec2 base = pos[gl_VertexID] * 0.5 + 0.5;
    uv = vec2(base.x, mix(base.y, 1.0 - base.y, y_flip));
}";

// BT.709 limited range (Rec.709, matches scale_vaapi out_color_matrix=bt709 and viewer shader).
const FRAG_Y_BT709: &str = "#version 330 core
in vec2 uv;
out float y_out;
uniform sampler2D src;
void main() {
    vec3 rgb = texture(src, uv).rgb;
    y_out = dot(rgb, vec3(0.182586, 0.614231, 0.062007)) + (16.0 / 255.0);
}";

const FRAG_UV_BT709: &str = "#version 330 core
in vec2 uv;
out vec2 uv_out;
uniform sampler2D src;
void main() {
    vec3 rgb = texture(src, uv).rgb;
    float u = dot(rgb, vec3(-0.100644, -0.338572, 0.439216)) + (128.0 / 255.0);
    float v = dot(rgb, vec3(0.439216, -0.398942, -0.040274)) + (128.0 / 255.0);
    uv_out = vec2(u, v);
}";

const FRAG_U_BT709: &str = "#version 330 core
in vec2 uv;
out float u_out;
uniform sampler2D src;
void main() {
    vec3 rgb = texture(src, uv).rgb;
    u_out = dot(rgb, vec3(-0.100644, -0.338572, 0.439216)) + (128.0 / 255.0);
}";

const FRAG_V_BT709: &str = "#version 330 core
in vec2 uv;
out float v_out;
uniform sampler2D src;
void main() {
    vec3 rgb = texture(src, uv).rgb;
    v_out = dot(rgb, vec3(0.439216, -0.398942, -0.040274)) + (128.0 / 255.0);
}";

// BT.2020 NCL limited range (for 10-bit HDR P010: sRGB -> linear -> BT.2020 -> PQ ST.2084 -> YCbCr).
const FRAG_Y_BT2020_PQ: &str = "#version 330 core
in vec2 uv;
out float y_out;
uniform sampler2D src;
vec3 srgb_to_linear(vec3 c) {
    return mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)), step(vec3(0.04045), c));
}
vec3 linear_to_pq(vec3 l) {
    // Map SDR white (1.0) to 203 nits (ITU-R BT.2408 reference white) out of 10000 nits.
    vec3 y = clamp(l * (203.0 / 10000.0), 0.0, 1.0);
    vec3 ym = pow(y, vec3(0.1593017578125));
    return pow((0.8359375 + 18.8515625 * ym) / (1.0 + 18.6875 * ym), vec3(78.84375));
}
void main() {
    vec3 lin709 = srgb_to_linear(texture(src, uv).rgb);
    mat3 m709_to_2020 = mat3(
        0.627404, 0.069097, 0.016391,
        0.329283, 0.919540, 0.088013,
        0.043313, 0.011362, 0.895595
    );
    vec3 pq = linear_to_pq(m709_to_2020 * lin709);
    float y = dot(pq, vec3(0.2627, 0.6780, 0.0593));
    y_out = (64.0 + 876.0 * y) / 1023.0;
}";

const FRAG_UV_BT2020_PQ: &str = "#version 330 core
in vec2 uv;
out vec2 uv_out;
uniform sampler2D src;
vec3 srgb_to_linear(vec3 c) {
    return mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)), step(vec3(0.04045), c));
}
vec3 linear_to_pq(vec3 l) {
    vec3 y = clamp(l * (203.0 / 10000.0), 0.0, 1.0);
    vec3 ym = pow(y, vec3(0.1593017578125));
    return pow((0.8359375 + 18.8515625 * ym) / (1.0 + 18.6875 * ym), vec3(78.84375));
}
void main() {
    vec3 lin709 = srgb_to_linear(texture(src, uv).rgb);
    mat3 m709_to_2020 = mat3(
        0.627404, 0.069097, 0.016391,
        0.329283, 0.919540, 0.088013,
        0.043313, 0.011362, 0.895595
    );
    vec3 pq = linear_to_pq(m709_to_2020 * lin709);
    float y = dot(pq, vec3(0.2627, 0.6780, 0.0593));
    float cb = (pq.b - y) / 1.8814;
    float cr = (pq.r - y) / 1.4746;
    uv_out = vec2((512.0 + 896.0 * cb) / 1023.0, (512.0 + 896.0 * cr) / 1023.0);
}";

fn compile_program(gl: &glow::Context, vert: &str, frag: &str) -> Result<glow::Program> {
    unsafe {
        let program = gl.create_program().map_err(anyhow::Error::msg)?;
        for (kind, src) in [(glow::VERTEX_SHADER, vert), (glow::FRAGMENT_SHADER, frag)] {
            let shader = gl.create_shader(kind).map_err(anyhow::Error::msg)?;
            gl.shader_source(shader, src);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                let log = gl.get_shader_info_log(shader);
                gl.delete_shader(shader);
                gl.delete_program(program);
                bail!("CUDA-GL shader compile failed: {log}");
            }
            gl.attach_shader(program, shader);
            gl.delete_shader(shader);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            let log = gl.get_program_info_log(program);
            gl.delete_program(program);
            bail!("CUDA-GL shader link failed: {log}");
        }
        Ok(program)
    }
}

struct SharedNvidiaEgl {
    api: egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    config: egl::Config,
}

unsafe impl Send for SharedNvidiaEgl {}
unsafe impl Sync for SharedNvidiaEgl {}

/// Process-wide initialized NVIDIA headless EGL display.
fn shared_nvidia_egl() -> Result<&'static SharedNvidiaEgl> {
    static SHARED: OnceLock<std::result::Result<SharedNvidiaEgl, String>> = OnceLock::new();
    let res = SHARED.get_or_init(|| {
        (|| -> Result<SharedNvidiaEgl> {
            let api = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required()? };
            const EGL_PLATFORM_DEVICE_EXT: egl::Enum = 0x313F;
            const EGL_EXTENSIONS: egl::Int = 0x3055;
            unsafe {
                let qdevs_ptr = api
                    .get_proc_address("eglQueryDevicesEXT")
                    .context("eglQueryDevicesEXT unavailable")?;
                let qdevstr_ptr = api
                    .get_proc_address("eglQueryDeviceStringEXT")
                    .context("eglQueryDeviceStringEXT unavailable")?;
                let qdevs: unsafe extern "system" fn(
                    c_int,
                    *mut *mut c_void,
                    *mut c_int,
                ) -> c_uint = std::mem::transmute(qdevs_ptr);
                let qdevstr: unsafe extern "system" fn(*mut c_void, c_int) -> *const c_char =
                    std::mem::transmute(qdevstr_ptr);
                let mut count = 0;
                ensure!(
                    qdevs(0, ptr::null_mut(), &mut count) != 0 && count > 0,
                    "no EGL devices"
                );
                let mut devices = vec![ptr::null_mut(); count as usize];
                ensure!(
                    qdevs(count, devices.as_mut_ptr(), &mut count) != 0,
                    "eglQueryDevicesEXT failed"
                );
                let mut chosen = ptr::null_mut();
                for &dev in &devices[..count as usize] {
                    let exts_ptr = qdevstr(dev, EGL_EXTENSIONS);
                    if exts_ptr.is_null() {
                        continue;
                    }
                    let exts = CStr::from_ptr(exts_ptr).to_string_lossy();
                    if exts.contains("EGL_NV_device_cuda") {
                        chosen = dev;
                        break;
                    }
                }
                ensure!(!chosen.is_null(), "no NVIDIA CUDA EGL device found");
                let display = api.get_platform_display(
                    EGL_PLATFORM_DEVICE_EXT,
                    chosen,
                    &[egl::ATTRIB_NONE],
                )?;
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
                    .context("no headless NVIDIA EGL config")?;
                Ok(SharedNvidiaEgl {
                    api,
                    display,
                    config,
                })
            }
        })()
        .map_err(|e| format!("{e:#}"))
    });
    match res {
        Ok(shared) => Ok(shared),
        Err(msg) => bail!("{msg}"),
    }
}

pub fn open_nvidia_headless_egl()
-> Result<(&'static egl::DynamicInstance<egl::EGL1_5>, egl::Display, egl::Context, glow::Context)> {
    let shared = shared_nvidia_egl()?;
    shared.api.bind_api(egl::OPENGL_API)?;
    let context = shared.api.create_context(
        shared.display,
        shared.config,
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
    if let Err(e) = shared
        .api
        .make_current(shared.display, None, None, Some(context))
    {
        let _ = shared.api.destroy_context(shared.display, context);
        return Err(e.into());
    }
    let gl = unsafe {
        glow::Context::from_loader_function(|name| {
            shared
                .api
                .get_proc_address(name)
                .map_or(ptr::null(), |p| p as *const _)
        })
    };
    Ok((&shared.api, shared.display, context, gl))
}

fn allocate_plane_texture(
    gl: &glow::Context,
    tex: glow::Texture,
    format: SurfaceFormat,
    width: u32,
    height: u32,
    plane: usize,
) {
    let (pw, ph, _) = format.plane_dims(width, height, plane);
    let (internal, fmt, ty) = match (format, plane) {
        (SurfaceFormat::Nv12, 0) | (SurfaceFormat::Yuv444p, _) => {
            (glow::R8 as i32, glow::RED, glow::UNSIGNED_BYTE)
        }
        (SurfaceFormat::Nv12, _) => (glow::RG8 as i32, glow::RG, glow::UNSIGNED_BYTE),
        (SurfaceFormat::P010, 0) => (glow::R16 as i32, glow::RED, glow::UNSIGNED_SHORT),
        (SurfaceFormat::P010, _) => (glow::RG16 as i32, glow::RG, glow::UNSIGNED_SHORT),
    };
    unsafe {
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            internal,
            pw as i32,
            ph as i32,
            0,
            fmt,
            ty,
            glow::PixelUnpackData::Slice(None),
        );
    }
}

fn choose_tfp_config(
    xlib: &xlib::Xlib,
    glx: &glx::Glx,
    display: *mut xlib::Display,
    screen: c_int,
    target_depth: u8,
) -> Option<TfpConfig> {
    let mut attrs = vec![
        glx::GLX_DRAWABLE_TYPE,
        glx::GLX_PIXMAP_BIT,
        glx::GLX_RENDER_TYPE,
        glx::GLX_RGBA_BIT,
        glx::GLX_X_RENDERABLE,
        1,
        glx::GLX_RED_SIZE,
        8,
        glx::GLX_GREEN_SIZE,
        8,
        glx::GLX_BLUE_SIZE,
        8,
    ];
    if target_depth == 32 {
        attrs.extend([
            glx::GLX_ALPHA_SIZE,
            8,
            GLX_BIND_TO_TEXTURE_RGBA_EXT,
            1,
        ]);
    } else {
        attrs.extend([GLX_BIND_TO_TEXTURE_RGB_EXT, 1]);
    }
    attrs.push(0);

    unsafe {
        let mut count = 0;
        let cfgs = (glx.glXChooseFBConfig)(display, screen, attrs.as_ptr(), &mut count);
        if cfgs.is_null() || count <= 0 {
            return None;
        }
        let slice = std::slice::from_raw_parts(cfgs, count as usize);
        let mut best: Option<(i32, TfpConfig)> = None;
        for &cfg in slice {
            let mut targets = 0;
            if (glx.glXGetFBConfigAttrib)(display, cfg, GLX_BIND_TO_TEXTURE_TARGETS_EXT, &mut targets)
                != 0
                || (targets & GLX_TEXTURE_2D_BIT_EXT) == 0
            {
                continue;
            }
            let vis = (glx.glXGetVisualFromFBConfig)(display, cfg);
            if vis.is_null() {
                continue;
            }
            let vis_depth = (*vis).depth;
            let vis_class = (*vis).class;
            (xlib.XFree)(vis.cast());
            if vis_depth != i32::from(target_depth) || vis_class != xlib::TrueColor {
                continue;
            }
            let mut buf_size = 0;
            let _ = (glx.glXGetFBConfigAttrib)(display, cfg, glx::GLX_BUFFER_SIZE, &mut buf_size);
            let mut dbl = 0;
            let _ = (glx.glXGetFBConfigAttrib)(display, cfg, glx::GLX_DOUBLEBUFFER, &mut dbl);
            let mut y_inv_raw = -1;
            let y_inverted = if (glx.glXGetFBConfigAttrib)(
                display,
                cfg,
                GLX_Y_INVERTED_EXT,
                &mut y_inv_raw,
            ) == 0
            {
                match y_inv_raw {
                    0 => Some(false),
                    1 => Some(true),
                    _ => None,
                }
            } else {
                None
            };
            let score = i32::from(buf_size == i32::from(target_depth)) * 2 + i32::from(dbl == 0);
            if best.as_ref().is_none_or(|(best_score, _)| score > *best_score) {
                best = Some((
                    score,
                    TfpConfig {
                        fbconfig: cfg,
                        y_inverted,
                    },
                ));
            }
        }
        (xlib.XFree)(cfgs.cast());
        best.map(|(_, cfg)| cfg)
    }
}

fn open_nvidia_x11_glx() -> Result<(GlBackend, glow::Context)> {
    crate::x11::init()?;
    let xlib = xlib::Xlib::open().context("libX11 unavailable")?;
    let glx = glx::Glx::open().context("libGLX unavailable")?;
    unsafe {
        let display = (xlib.XOpenDisplay)(ptr::null());
        ensure!(!display.is_null(), "XOpenDisplay failed for GLX TFP");
        let mut pbuffer: libc::c_ulong = 0;
        let mut context: glx::GLXContext = ptr::null_mut();
        let init = (|| -> Result<(
            GlxBindTexImageExtFn,
            GlxReleaseTexImageExtFn,
            Option<TfpConfig>,
            Option<TfpConfig>,
            glow::Context,
        )> {
            let screen = (xlib.XDefaultScreen)(display);
            let ext_ptr = (glx.glXQueryExtensionsString)(display, screen);
            ensure!(!ext_ptr.is_null(), "glXQueryExtensionsString returned null");
            let exts = CStr::from_ptr(ext_ptr).to_string_lossy();
            ensure!(
                exts.split_whitespace()
                    .any(|e| e == "GLX_EXT_texture_from_pixmap"),
                "GLX_EXT_texture_from_pixmap unavailable"
            );
            let bind_ptr = (glx.glXGetProcAddressARB)(c"glXBindTexImageEXT".as_ptr().cast())
                .context("glXBindTexImageEXT unavailable")?;
            let release_ptr =
                (glx.glXGetProcAddressARB)(c"glXReleaseTexImageEXT".as_ptr().cast())
                    .context("glXReleaseTexImageEXT unavailable")?;
            let bind_tex_image: GlxBindTexImageExtFn = std::mem::transmute(bind_ptr);
            let release_tex_image: GlxReleaseTexImageExtFn = std::mem::transmute(release_ptr);

            let pbuf_attrs = [
                glx::GLX_DRAWABLE_TYPE,
                glx::GLX_PBUFFER_BIT,
                glx::GLX_RENDER_TYPE,
                glx::GLX_RGBA_BIT,
                glx::GLX_RED_SIZE,
                8,
                glx::GLX_GREEN_SIZE,
                8,
                glx::GLX_BLUE_SIZE,
                8,
                0,
            ];
            let mut count = 0;
            let cfgs = (glx.glXChooseFBConfig)(display, screen, pbuf_attrs.as_ptr(), &mut count);
            ensure!(
                !cfgs.is_null() && count > 0,
                "no pbuffer GLX FBConfig available"
            );
            let pbuf_cfg = *cfgs;
            (xlib.XFree)(cfgs.cast());

            let fbconfig_24 = choose_tfp_config(&xlib, &glx, display, screen, 24);
            let fbconfig_32 = choose_tfp_config(&xlib, &glx, display, screen, 32);
            ensure!(
                fbconfig_24.is_some() || fbconfig_32.is_some(),
                "no 24/32-bit GLX_EXT_texture_from_pixmap FBConfig available"
            );

            pbuffer = (glx.glXCreatePbuffer)(
                display,
                pbuf_cfg,
                [GLX_PBUFFER_WIDTH, 1, GLX_PBUFFER_HEIGHT, 1, 0].as_ptr(),
            );
            ensure!(pbuffer != 0, "glXCreatePbuffer failed");

            if let Some(create_ptr) =
                (glx.glXGetProcAddressARB)(c"glXCreateContextAttribsARB".as_ptr().cast())
            {
                let create_ctx: GlxCreateContextAttribsArbFn = std::mem::transmute(create_ptr);
                let ctx_attrs = [
                    GLX_CONTEXT_MAJOR_VERSION_ARB,
                    3,
                    GLX_CONTEXT_MINOR_VERSION_ARB,
                    3,
                    GLX_CONTEXT_PROFILE_MASK_ARB,
                    GLX_CONTEXT_CORE_PROFILE_BIT_ARB,
                    0,
                ];
                context = create_ctx(display, pbuf_cfg, ptr::null_mut(), 1, ctx_attrs.as_ptr());
            }
            if context.is_null() {
                context = (glx.glXCreateNewContext)(
                    display,
                    pbuf_cfg,
                    glx::GLX_RGBA_TYPE,
                    ptr::null_mut(),
                    1,
                );
            }
            ensure!(!context.is_null(), "GLX context creation failed");
            ensure!(
                (glx.glXMakeContextCurrent)(display, pbuffer, pbuffer, context) != 0,
                "glXMakeContextCurrent failed"
            );

            let gl = glow::Context::from_loader_function(|name| {
                CString::new(name)
                    .ok()
                    .and_then(|c| (glx.glXGetProcAddressARB)(c.as_ptr().cast()))
                    .map_or(ptr::null(), |p| p as *const _)
            });
            let vendor = gl.get_parameter_string(glow::VENDOR);
            ensure!(
                vendor.to_ascii_lowercase().contains("nvidia"),
                "X11 GLX vendor is '{vendor}', not NVIDIA"
            );

            Ok((bind_tex_image, release_tex_image, fbconfig_24, fbconfig_32, gl))
        })();

        match init {
            Ok((bind_tex_image, release_tex_image, fbconfig_24, fbconfig_32, gl)) => Ok((
                GlBackend::X11Glx {
                    xlib,
                    glx,
                    display,
                    pbuffer,
                    context,
                    bind_tex_image,
                    release_tex_image,
                    fbconfig_24,
                    fbconfig_32,
                    tfp_cache: HashMap::new(),
                },
                gl,
            )),
            Err(e) => {
                let _ = (glx.glXMakeContextCurrent)(display, 0, 0, ptr::null_mut());
                if !context.is_null() {
                    (glx.glXDestroyContext)(display, context);
                }
                if pbuffer != 0 {
                    (glx.glXDestroyPbuffer)(display, pbuffer);
                }
                let _xext = crate::x11::lock_xext();
                (xlib.XCloseDisplay)(display);
                Err(e)
            }
        }
    }
}

fn open_nvidia_egl_backend() -> Result<(GlBackend, glow::Context)> {
    let (egl_api, egl_display, egl_context, gl) = open_nvidia_headless_egl()?;
    let bind_ptr = match egl_api.get_proc_address("glEGLImageTargetTexture2DOES") {
        Some(ptr) => ptr,
        None => {
            let _ = egl_api.make_current(egl_display, None, None, None);
            let _ = egl_api.destroy_context(egl_display, egl_context);
            bail!("glEGLImageTargetTexture2DOES unavailable");
        }
    };
    let bind_egl_image: unsafe extern "system" fn(u32, *const c_void) =
        unsafe { std::mem::transmute(bind_ptr) };
    Ok((
        GlBackend::HeadlessEgl {
            egl_api,
            egl_display,
            egl_context,
            bind_egl_image,
            dmabuf_cache: HashMap::new(),
        },
        gl,
    ))
}

impl CudaGlConverter {
    pub unsafe fn new(
        cuda_device_ref: *mut ff::ffi::AVBufferRef,
        width: u32,
        height: u32,
        format: SurfaceFormat,
        hdr: bool,
        prefer_x11_glx: bool,
    ) -> Result<Self> {
        let cuda = CudaApi::load()?;
        let (cuda_ctx, cuda_stream) = unsafe { device_cuda_context(cuda_device_ref)? };
        if prefer_x11_glx {
            match open_nvidia_x11_glx().and_then(|(backend, gl)| {
                Self::new_with_backend(
                    cuda,
                    cuda_ctx,
                    cuda_stream,
                    backend,
                    gl,
                    width,
                    height,
                    format,
                    hdr,
                )
            }) {
                Ok(conv) => return Ok(conv),
                Err(e) => {
                    eprintln!("NVIDIA GLX TFP unavailable; falling back to headless EGL: {e:#}");
                }
            }
        }
        let (backend, gl) = open_nvidia_egl_backend()?;
        Self::new_with_backend(
            cuda,
            cuda_ctx,
            cuda_stream,
            backend,
            gl,
            width,
            height,
            format,
            hdr,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_backend(
        cuda: &'static CudaApi,
        cuda_ctx: CuContext,
        cuda_stream: CuStream,
        mut backend: GlBackend,
        gl: glow::Context,
        width: u32,
        height: u32,
        format: SurfaceFormat,
        hdr: bool,
    ) -> Result<Self> {
        let (frag_y, frag_uv, frag_v) = match (format, hdr) {
            (SurfaceFormat::Yuv444p, _) => (FRAG_Y_BT709, FRAG_U_BT709, Some(FRAG_V_BT709)),
            (SurfaceFormat::P010, true) => (FRAG_Y_BT2020_PQ, FRAG_UV_BT2020_PQ, None),
            _ => (FRAG_Y_BT709, FRAG_UV_BT709, None),
        };
        let prog_y = match compile_program(&gl, VERT_FS_TRI, frag_y) {
            Ok(p) => p,
            Err(e) => {
                backend.destroy();
                return Err(e);
            }
        };
        let prog_uv = match compile_program(&gl, VERT_FS_TRI, frag_uv) {
            Ok(p) => p,
            Err(e) => {
                unsafe { gl.delete_program(prog_y) };
                backend.destroy();
                return Err(e);
            }
        };
        let prog_v = match frag_v
            .map(|src| compile_program(&gl, VERT_FS_TRI, src))
            .transpose()
        {
            Ok(p) => p,
            Err(e) => {
                unsafe {
                    gl.delete_program(prog_y);
                    gl.delete_program(prog_uv);
                }
                backend.destroy();
                return Err(e);
            }
        };

        let plane_count = format.plane_count();
        unsafe {
            let y_flip_locs = [
                gl.get_uniform_location(prog_y, "y_flip"),
                gl.get_uniform_location(prog_uv, "y_flip"),
                prog_v.and_then(|p| gl.get_uniform_location(p, "y_flip")),
            ];
            let mut vao = None;
            let mut texs = [None; 3];
            let mut fbos = [None; 3];
            let mut tex_src_cpu = None;
            let mut tex_src_dmabuf = None;
            let mut cuda_res = [ptr::null_mut(); 3];

            let init_res = (|| -> Result<()> {
                vao = Some(gl.create_vertex_array().map_err(anyhow::Error::msg)?);
                for plane in 0..plane_count {
                    let tex = gl.create_texture().map_err(anyhow::Error::msg)?;
                    allocate_plane_texture(&gl, tex, format, width, height, plane);
                    let fbo = gl.create_framebuffer().map_err(anyhow::Error::msg)?;
                    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
                    gl.framebuffer_texture_2d(
                        glow::FRAMEBUFFER,
                        glow::COLOR_ATTACHMENT0,
                        glow::TEXTURE_2D,
                        Some(tex),
                        0,
                    );
                    texs[plane] = Some(tex);
                    fbos[plane] = Some(fbo);
                    ensure!(
                        gl.check_framebuffer_status(glow::FRAMEBUFFER)
                            == glow::FRAMEBUFFER_COMPLETE,
                        "CUDA-GL plane {plane} FBO incomplete"
                    );
                }
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);

                let src_cpu = gl.create_texture().map_err(anyhow::Error::msg)?;
                let src_dmabuf = gl.create_texture().map_err(anyhow::Error::msg)?;
                tex_src_cpu = Some(src_cpu);
                tex_src_dmabuf = Some(src_dmabuf);
                for tex in [src_cpu, src_dmabuf] {
                    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    gl.tex_parameter_i32(
                        glow::TEXTURE_2D,
                        glow::TEXTURE_MIN_FILTER,
                        glow::LINEAR as i32,
                    );
                    gl.tex_parameter_i32(
                        glow::TEXTURE_2D,
                        glow::TEXTURE_MAG_FILTER,
                        glow::LINEAR as i32,
                    );
                    gl.tex_parameter_i32(
                        glow::TEXTURE_2D,
                        glow::TEXTURE_WRAP_S,
                        glow::CLAMP_TO_EDGE as i32,
                    );
                    gl.tex_parameter_i32(
                        glow::TEXTURE_2D,
                        glow::TEXTURE_WRAP_T,
                        glow::CLAMP_TO_EDGE as i32,
                    );
                }
                gl.bind_texture(glow::TEXTURE_2D, None);

                cu_check((cuda.cu_ctx_push_current)(cuda_ctx), "cuCtxPushCurrent")?;
                let reg_result = (|| -> Result<()> {
                    for plane in 0..plane_count {
                        cu_check(
                            (cuda.cu_graphics_gl_register_image)(
                                &mut cuda_res[plane],
                                texs[plane].unwrap().0.get(),
                                GL_TEXTURE_2D,
                                CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY,
                            ),
                            "cuGraphicsGLRegisterImage",
                        )?;
                    }
                    Ok(())
                })();
                let mut popped = ptr::null_mut();
                let _ = (cuda.cu_ctx_pop_current)(&mut popped);
                reg_result
            })();

            if let Err(e) = init_res {
                if (cuda.cu_ctx_push_current)(cuda_ctx) == CUDA_SUCCESS {
                    for res in cuda_res.iter_mut().take(plane_count) {
                        if !res.is_null() {
                            let _ = (cuda.cu_graphics_unregister_resource)(*res);
                        }
                    }
                    let mut popped = ptr::null_mut();
                    let _ = (cuda.cu_ctx_pop_current)(&mut popped);
                }
                for fbo in fbos.into_iter().flatten() {
                    gl.delete_framebuffer(fbo);
                }
                for tex in texs.into_iter().flatten() {
                    gl.delete_texture(tex);
                }
                if let Some(t) = tex_src_cpu {
                    gl.delete_texture(t);
                }
                if let Some(t) = tex_src_dmabuf {
                    gl.delete_texture(t);
                }
                if let Some(v) = vao {
                    gl.delete_vertex_array(v);
                }
                gl.delete_program(prog_y);
                gl.delete_program(prog_uv);
                if let Some(p) = prog_v {
                    gl.delete_program(p);
                }
                backend.destroy();
                return Err(e);
            }

            Ok(Self {
                cuda,
                cuda_ctx,
                cuda_stream,
                backend,
                gl,
                width,
                height,
                format,
                prog_y,
                prog_uv,
                prog_v,
                y_flip_locs,
                vao: vao.unwrap(),
                fbos,
                texs,
                tex_src_cpu: tex_src_cpu.unwrap(),
                tex_src_dmabuf: tex_src_dmabuf.unwrap(),
                cpu_tex_allocated: false,
                cuda_res,
            })
        }
    }

    pub fn supports_x11_pixmap(&self) -> bool {
        matches!(self.backend, GlBackend::X11Glx { .. })
    }

    fn make_current(&self) -> Result<()> {
        self.backend.make_current()
    }

    fn render_and_copy_to_cuda(
        &mut self,
        src_tex: glow::Texture,
        y_flip: f32,
        dst_cuda: &mut ff::frame::Video,
    ) -> Result<()> {
        let plane_count = self.format.plane_count();
        unsafe {
            let gl = &self.gl;
            gl.bind_vertex_array(Some(self.vao));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(src_tex));

            let progs = [Some(self.prog_y), Some(self.prog_uv), self.prog_v];
            for plane in 0..plane_count {
                let (pw, ph, _) = self.format.plane_dims(self.width, self.height, plane);
                gl.bind_framebuffer(glow::FRAMEBUFFER, self.fbos[plane]);
                gl.viewport(0, 0, pw as i32, ph as i32);
                gl.use_program(progs[plane]);
                gl.uniform_1_f32(self.y_flip_locs[plane].as_ref(), y_flip);
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
            }

            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.flush();

            cu_check(
                (self.cuda.cu_ctx_push_current)(self.cuda_ctx),
                "cuCtxPushCurrent",
            )?;
            let copy_res = (|| -> Result<()> {
                cu_check(
                    (self.cuda.cu_graphics_map_resources)(
                        plane_count as c_uint,
                        self.cuda_res.as_mut_ptr(),
                        self.cuda_stream,
                    ),
                    "cuGraphicsMapResources",
                )?;
                let inner = (|| -> Result<()> {
                    let av = dst_cuda.as_ptr();
                    for plane in 0..plane_count {
                        let mut array: CuArray = ptr::null_mut();
                        cu_check(
                            (self.cuda.cu_graphics_sub_resource_get_mapped_array)(
                                &mut array,
                                self.cuda_res[plane],
                                0,
                                0,
                            ),
                            "cuGraphicsSubResourceGetMappedArray",
                        )?;
                        let (_, ph, width_in_bytes) =
                            self.format.plane_dims(self.width, self.height, plane);
                        let cpy = CudaMemcpy2D {
                            src_memory_type: CU_MEMORYTYPE_ARRAY,
                            src_array: array,
                            dst_memory_type: CU_MEMORYTYPE_DEVICE,
                            dst_device: (*av).data[plane] as CuDevicePtr,
                            dst_pitch: (*av).linesize[plane] as usize,
                            width_in_bytes,
                            height: ph as usize,
                            ..Default::default()
                        };
                        cu_check(
                            (self.cuda.cu_memcpy_2d_async)(&cpy, self.cuda_stream),
                            "cuMemcpy2DAsync(GL->CUDA)",
                        )?;
                    }
                    Ok(())
                })();
                let unmap_err = (self.cuda.cu_graphics_unmap_resources)(
                    plane_count as c_uint,
                    self.cuda_res.as_mut_ptr(),
                    self.cuda_stream,
                );
                inner?;
                cu_check(unmap_err, "cuGraphicsUnmapResources")?;
                Ok(())
            })();
            let mut popped = ptr::null_mut();
            let _ = (self.cuda.cu_ctx_pop_current)(&mut popped);
            copy_res
        }
    }

    pub fn convert_x11_pixmap(
        &mut self,
        slot_id: u64,
        x11_pixmap: u32,
        depth: u8,
        keep_alive: X11PixmapKeepAlive,
        dst_cuda: &mut ff::frame::Video,
    ) -> Result<()> {
        self.make_current()?;
        let mut ephemeral_entry: Option<TfpPixmapEntry> = None;
        let (glx_pixmap, y_inverted, bind_tex_image, release_tex_image, display, is_new) = {
            let GlBackend::X11Glx {
                xlib,
                glx,
                display,
                bind_tex_image,
                release_tex_image,
                fbconfig_24,
                fbconfig_32,
                tfp_cache,
                ..
            } = &mut self.backend
            else {
                bail!("X11 pixmap conversion requires GLX backend");
            };
            let is_new = slot_id == 0 || !tfp_cache.contains_key(&slot_id);
            let (glx_pixmap, y_inverted) = if is_new {
                if slot_id != 0 && tfp_cache.len() >= 16 {
                    let evicted: Vec<TfpPixmapEntry> =
                        tfp_cache.drain().map(|(_, e)| e).collect();
                    unsafe {
                        for entry in &evicted {
                            (glx.glXDestroyPixmap)(*display, entry.glx_pixmap);
                        }
                        (xlib.XSync)(*display, 0);
                    }
                    drop(evicted);
                }
                let (cfg, tex_fmt) = match depth {
                    32 => (
                        fbconfig_32
                            .as_ref()
                            .context("no depth-32 GLX TFP FBConfig")?,
                        GLX_TEXTURE_FORMAT_RGBA_EXT,
                    ),
                    24 => (
                        fbconfig_24
                            .as_ref()
                            .context("no depth-24 GLX TFP FBConfig")?,
                        GLX_TEXTURE_FORMAT_RGB_EXT,
                    ),
                    other => bail!("unsupported X11 pixmap depth {other} for GLX TFP"),
                };
                let attrs = [
                    GLX_TEXTURE_TARGET_EXT,
                    GLX_TEXTURE_2D_EXT,
                    GLX_TEXTURE_FORMAT_EXT,
                    tex_fmt,
                    GLX_MIPMAP_TEXTURE_EXT,
                    0,
                    0,
                ];
                let glx_pixmap = unsafe {
                    let pm = (glx.glXCreatePixmap)(
                        *display,
                        cfg.fbconfig,
                        libc::c_ulong::from(x11_pixmap),
                        attrs.as_ptr(),
                    );
                    (xlib.XSync)(*display, 0);
                    pm
                };
                ensure!(glx_pixmap != 0, "glXCreatePixmap failed for X11 pixmap");
                let y_inverted = match cfg.y_inverted {
                    Some(v) => v,
                    None => unsafe {
                        let mut val: c_uint = 1;
                        (glx.glXQueryDrawable)(*display, glx_pixmap, GLX_Y_INVERTED_EXT, &mut val);
                        val != 0
                    },
                };
                let entry = TfpPixmapEntry {
                    glx_pixmap,
                    y_inverted,
                    _keep_alive: keep_alive,
                };
                if slot_id != 0 {
                    tfp_cache.insert(slot_id, entry);
                } else {
                    ephemeral_entry = Some(entry);
                }
                (glx_pixmap, y_inverted)
            } else {
                let entry = &tfp_cache[&slot_id];
                (entry.glx_pixmap, entry.y_inverted)
            };
            (
                glx_pixmap,
                y_inverted,
                *bind_tex_image,
                *release_tex_image,
                *display,
                is_new,
            )
        };

        unsafe {
            if is_new {
                while self.gl.get_error() != glow::NO_ERROR {}
            }
            self.gl
                .bind_texture(glow::TEXTURE_2D, Some(self.tex_src_dmabuf));
            bind_tex_image(display, glx_pixmap, GLX_FRONT_LEFT_EXT, ptr::null());
            if is_new {
                let err = self.gl.get_error();
                if err != glow::NO_ERROR {
                    release_tex_image(display, glx_pixmap, GLX_FRONT_LEFT_EXT);
                    self.gl.bind_texture(glow::TEXTURE_2D, None);
                    if let GlBackend::X11Glx {
                        xlib,
                        glx,
                        tfp_cache,
                        ..
                    } = &mut self.backend
                    {
                        let broken = if slot_id != 0 {
                            tfp_cache.remove(&slot_id)
                        } else {
                            ephemeral_entry.take()
                        };
                        if let Some(entry) = broken {
                            (glx.glXDestroyPixmap)(display, entry.glx_pixmap);
                            (xlib.XSync)(display, 0);
                            drop(entry);
                        }
                    }
                    bail!("NVIDIA GLX TFP bind error {err:#x}");
                }
            }
        }

        let res = self.render_and_copy_to_cuda(
            self.tex_src_dmabuf,
            glx_tfp_y_flip(y_inverted),
            dst_cuda,
        );

        unsafe {
            self.gl
                .bind_texture(glow::TEXTURE_2D, Some(self.tex_src_dmabuf));
            release_tex_image(display, glx_pixmap, GLX_FRONT_LEFT_EXT);
            self.gl.bind_texture(glow::TEXTURE_2D, None);
            self.gl.flush();
            if let Some(entry) = ephemeral_entry
                && let GlBackend::X11Glx { xlib, glx, .. } = &self.backend
            {
                (glx.glXDestroyPixmap)(display, entry.glx_pixmap);
                (xlib.XSync)(display, 0);
                drop(entry);
            }
        }
        res
    }

    pub fn convert_dmabuf(
        &mut self,
        slot_id: u64,
        dmabuf: &ff::frame::Video,
        dst_cuda: &mut ff::frame::Video,
    ) -> Result<()> {
        self.make_current()?;
        let mut ephemeral_image = None;
        unsafe {
            let desc = (*dmabuf.as_ptr()).data[0].cast::<ff::ffi::AVDRMFrameDescriptor>();
            ensure!(!desc.is_null(), "missing DMA-BUF descriptor");
            let desc = &*desc;
            ensure!(
                desc.nb_layers >= 1 && desc.layers[0].nb_planes >= 1 && desc.nb_objects >= 1,
                "invalid DMA-BUF layout for CUDA-GL import"
            );
            let layer = &desc.layers[0];
            let plane = &layer.planes[0];
            let obj = &desc.objects[plane.object_index as usize];
            ensure!(
                obj.fd >= 0 && plane.pitch > 0 && plane.offset >= 0,
                "invalid DMA-BUF bounds"
            );
            let GlBackend::HeadlessEgl {
                egl_api,
                egl_display,
                bind_egl_image,
                dmabuf_cache,
                ..
            } = &mut self.backend
            else {
                bail!("DMA-BUF conversion requires headless EGL backend");
            };
            let is_new = slot_id == 0 || !dmabuf_cache.contains_key(&slot_id);
            let image = if is_new {
                if slot_id != 0 && dmabuf_cache.len() >= 16 {
                    for (_, img) in dmabuf_cache.drain() {
                        let _ = egl_api.destroy_image(*egl_display, img);
                    }
                }
                let mut attrs: Vec<usize> = vec![
                    egl::WIDTH as usize,
                    self.width as usize,
                    egl::HEIGHT as usize,
                    self.height as usize,
                    0x3271,
                    layer.format as usize,
                    0x3272,
                    obj.fd as usize,
                    0x3273,
                    plane.offset as usize,
                    0x3274,
                    plane.pitch as usize,
                ];
                if obj.format_modifier != 0x00ff_ffff_ffff_ffff {
                    attrs.extend([
                        0x3443,
                        obj.format_modifier as u32 as usize,
                        0x3444,
                        (obj.format_modifier >> 32) as u32 as usize,
                    ]);
                }
                attrs.push(egl::ATTRIB_NONE);
                let img = egl_api.create_image(
                    *egl_display,
                    egl::Context::from_ptr(ptr::null_mut()),
                    0x3270,
                    egl::ClientBuffer::from_ptr(ptr::null_mut()),
                    &attrs,
                )?;
                if slot_id != 0 {
                    dmabuf_cache.insert(slot_id, img);
                } else {
                    ephemeral_image = Some(img);
                }
                img
            } else {
                dmabuf_cache[&slot_id]
            };
            self.gl
                .bind_texture(glow::TEXTURE_2D, Some(self.tex_src_dmabuf));
            (*bind_egl_image)(glow::TEXTURE_2D, image.as_ptr());
            if is_new {
                let err = self.gl.get_error();
                if err != glow::NO_ERROR {
                    if slot_id != 0 {
                        if let Some(img) = dmabuf_cache.remove(&slot_id) {
                            let _ = egl_api.destroy_image(*egl_display, img);
                        }
                    } else if let Some(img) = ephemeral_image.take() {
                        let _ = egl_api.destroy_image(*egl_display, img);
                    }
                    bail!("NVIDIA EGL DMA-BUF bind error {err:#x}");
                }
            }
        }
        let res = self.render_and_copy_to_cuda(self.tex_src_dmabuf, 0.0, dst_cuda);
        if let Some(img) = ephemeral_image
            && let GlBackend::HeadlessEgl {
                egl_api,
                egl_display,
                ..
            } = &self.backend
        {
            let _ = egl_api.destroy_image(*egl_display, img);
        }
        res
    }

    pub fn convert_bgra(
        &mut self,
        bgra: &ff::frame::Video,
        dst_cuda: &mut ff::frame::Video,
    ) -> Result<()> {
        self.make_current()?;
        unsafe {
            let gl = &self.gl;
            gl.bind_texture(glow::TEXTURE_2D, Some(self.tex_src_cpu));
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, (bgra.stride(0) / 4) as i32);
            if !self.cpu_tex_allocated {
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    self.width as i32,
                    self.height as i32,
                    0,
                    glow::BGRA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(bgra.data(0))),
                );
                self.cpu_tex_allocated = true;
            } else {
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    self.width as i32,
                    self.height as i32,
                    glow::BGRA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(bgra.data(0))),
                );
            }
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        }
        self.render_and_copy_to_cuda(self.tex_src_cpu, 0.0, dst_cuda)
    }
}

impl Drop for CudaGlConverter {
    fn drop(&mut self) {
        let _ = self.make_current();
        unsafe {
            if (self.cuda.cu_ctx_push_current)(self.cuda_ctx) == CUDA_SUCCESS {
                for res in &mut self.cuda_res {
                    if !res.is_null() {
                        let _ = (self.cuda.cu_graphics_unregister_resource)(*res);
                        *res = ptr::null_mut();
                    }
                }
                let mut popped = ptr::null_mut();
                let _ = (self.cuda.cu_ctx_pop_current)(&mut popped);
            }
            for fbo in self.fbos.into_iter().flatten() {
                self.gl.delete_framebuffer(fbo);
            }
            for tex in self.texs.into_iter().flatten() {
                self.gl.delete_texture(tex);
            }
            self.gl.delete_texture(self.tex_src_cpu);
            self.gl.delete_texture(self.tex_src_dmabuf);
            self.gl.delete_vertex_array(self.vao);
            self.gl.delete_program(self.prog_y);
            self.gl.delete_program(self.prog_uv);
            if let Some(p) = self.prog_v {
                self.gl.delete_program(p);
            }
        }
        self.backend.destroy();
    }
}

/// Zero-copy NVIDIA viewer presentation helper supporting NV12, 10-bit P010, and YUV444P.
pub struct CudaGlRegistration {
    cuda: &'static CudaApi,
    cuda_ctx: CuContext,
    resources: [CuGraphicsResource; 3],
    format: SurfaceFormat,
    width: u32,
    height: u32,
}

impl CudaGlRegistration {
    pub unsafe fn register(
        gl: &glow::Context,
        cuda_ctx: CuContext,
        textures: [glow::Texture; 3],
        format: SurfaceFormat,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let cuda = CudaApi::load()?;
        let plane_count = format.plane_count();
        unsafe {
            for plane in 0..plane_count {
                allocate_plane_texture(gl, textures[plane], format, width, height, plane);
                gl.bind_texture(glow::TEXTURE_2D, Some(textures[plane]));
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MIN_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MAG_FILTER,
                    glow::LINEAR as i32,
                );
            }
            gl.bind_texture(glow::TEXTURE_2D, None);

            cu_check((cuda.cu_ctx_push_current)(cuda_ctx), "cuCtxPushCurrent")?;
            let mut resources = [ptr::null_mut(); 3];
            let reg = (|| -> Result<()> {
                for plane in 0..plane_count {
                    cu_check(
                        (cuda.cu_graphics_gl_register_image)(
                            &mut resources[plane],
                            textures[plane].0.get(),
                            GL_TEXTURE_2D,
                            CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD,
                        ),
                        "cuGraphicsGLRegisterImage",
                    )?;
                }
                Ok(())
            })();
            let mut popped = ptr::null_mut();
            let _ = (cuda.cu_ctx_pop_current)(&mut popped);
            if let Err(e) = reg {
                if (cuda.cu_ctx_push_current)(cuda_ctx) == CUDA_SUCCESS {
                    for res in resources.iter_mut().take(plane_count) {
                        if !res.is_null() {
                            let _ = (cuda.cu_graphics_unregister_resource)(*res);
                        }
                    }
                    let _ = (cuda.cu_ctx_pop_current)(&mut popped);
                }
                return Err(e);
            }
            Ok(Self {
                cuda,
                cuda_ctx,
                resources,
                format,
                width,
                height,
            })
        }
    }

    pub fn matches(&self, cuda_ctx: CuContext, format: SurfaceFormat, width: u32, height: u32) -> bool {
        self.cuda_ctx == cuda_ctx
            && self.format == format
            && self.width == width
            && self.height == height
    }

    pub unsafe fn copy_from_frame(&mut self, frame: &ff::frame::Video, stream: CuStream) -> Result<()> {
        let plane_count = self.format.plane_count();
        unsafe {
            cu_check(
                (self.cuda.cu_ctx_push_current)(self.cuda_ctx),
                "cuCtxPushCurrent",
            )?;
            let res = (|| -> Result<()> {
                cu_check(
                    (self.cuda.cu_graphics_map_resources)(
                        plane_count as c_uint,
                        self.resources.as_mut_ptr(),
                        stream,
                    ),
                    "cuGraphicsMapResources",
                )?;
                let inner = (|| -> Result<()> {
                    let av = frame.as_ptr();
                    for plane in 0..plane_count {
                        let mut array: CuArray = ptr::null_mut();
                        cu_check(
                            (self.cuda.cu_graphics_sub_resource_get_mapped_array)(
                                &mut array,
                                self.resources[plane],
                                0,
                                0,
                            ),
                            "cuGraphicsSubResourceGetMappedArray",
                        )?;
                        let (_, ph, width_in_bytes) =
                            self.format.plane_dims(self.width, self.height, plane);
                        let cpy = CudaMemcpy2D {
                            src_memory_type: CU_MEMORYTYPE_DEVICE,
                            src_device: (*av).data[plane] as CuDevicePtr,
                            src_pitch: (*av).linesize[plane] as usize,
                            dst_memory_type: CU_MEMORYTYPE_ARRAY,
                            dst_array: array,
                            width_in_bytes,
                            height: ph as usize,
                            ..Default::default()
                        };
                        cu_check(
                            (self.cuda.cu_memcpy_2d_async)(&cpy, stream),
                            "cuMemcpy2DAsync(CUDA->GL)",
                        )?;
                    }
                    Ok(())
                })();
                let unmap = (self.cuda.cu_graphics_unmap_resources)(
                    plane_count as c_uint,
                    self.resources.as_mut_ptr(),
                    stream,
                );
                inner?;
                cu_check(unmap, "cuGraphicsUnmapResources")?;
                Ok(())
            })();
            let mut popped = ptr::null_mut();
            let _ = (self.cuda.cu_ctx_pop_current)(&mut popped);
            res
        }
    }
}

impl Drop for CudaGlRegistration {
    fn drop(&mut self) {
        unsafe {
            if (self.cuda.cu_ctx_push_current)(self.cuda_ctx) == CUDA_SUCCESS {
                for res in &mut self.resources {
                    if !res.is_null() {
                        let _ = (self.cuda.cu_graphics_unregister_resource)(*res);
                        *res = ptr::null_mut();
                    }
                }
                let mut popped = ptr::null_mut();
                let _ = (self.cuda.cu_ctx_pop_current)(&mut popped);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glx_tfp_y_flip_matches_fbo_top_row_convention() {
        // GLX_Y_INVERTED_EXT == true => t=0.0 is top of X11 pixmap => matches FBO row 0 (no flip).
        assert_eq!(glx_tfp_y_flip(true), 0.0);
        // GLX_Y_INVERTED_EXT == false => t=1.0 is top of X11 pixmap => invert uv.y.
        assert_eq!(glx_tfp_y_flip(false), 1.0);
    }
}
