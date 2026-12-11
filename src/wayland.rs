use crate::{capture_gpu::GpuFrame, x11::CapturedFrame};
use anyhow::{Context, Result, bail, ensure};
use ffmpeg_next::{ffi, format::Pixel, frame::Video};
use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
    os::fd::{IntoRawFd, OwnedFd, RawFd},
    ptr,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use zbus::{
    blocking::{Connection, Proxy},
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

// Verified ABI constants from pipewire-0.3 / spa-0.2 headers.
const PW_VERSION_STREAM_EVENTS: u32 = 2;
const PW_DIRECTION_INPUT: u32 = 0;
const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;

const SPA_TYPE_ID: u32 = 3;
const SPA_TYPE_INT: u32 = 4;
const SPA_TYPE_LONG: u32 = 5;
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
const SPA_FORMAT_VIDEO_MODIFIER: u32 = 131_074;
const SPA_FORMAT_VIDEO_SIZE: u32 = 131_075;
const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 131_076;

const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;

const SPA_PARAM_BUFFERS_BUFFERS: u32 = 1;
const SPA_PARAM_BUFFERS_DATA_TYPE: u32 = 6;

const SPA_POD_PROP_FLAG_DONT_FIXATE: u32 = 1 << 4;

const SPA_VIDEO_FORMAT_RGBX: u32 = 7;
const SPA_VIDEO_FORMAT_BGRX: u32 = 8;
const SPA_VIDEO_FORMAT_RGBA: u32 = 11;
const SPA_VIDEO_FORMAT_BGRA: u32 = 12;

const SPA_DATA_MEM_PTR: u32 = 1;
const SPA_DATA_MEM_FD: u32 = 2;
const SPA_DATA_DMABUF: u32 = 3;

const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

#[repr(C)]
struct SpaHook {
    link: [*mut c_void; 2],
    cb: [*mut c_void; 2],
    removed: *mut c_void,
    priv_: *mut c_void,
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
    context_new: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
    context_connect_fd: unsafe extern "C" fn(*mut c_void, c_int, *mut c_void, usize) -> *mut c_void,
    context_destroy: unsafe extern "C" fn(*mut c_void),
    core_disconnect: unsafe extern "C" fn(*mut c_void) -> c_int,
    properties_new: unsafe extern "C" fn(*const c_char, ...) -> *mut c_void,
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
            context_new: sym!("pw_context_new"),
            context_connect_fd: sym!("pw_context_connect_fd"),
            context_destroy: sym!("pw_context_destroy"),
            core_disconnect: sym!("pw_core_disconnect"),
            properties_new: sym!("pw_properties_new"),
            stream_new: sym!("pw_stream_new"),
            stream_add_listener: sym!("pw_stream_add_listener"),
            stream_connect: sym!("pw_stream_connect"),
            stream_update_params: sym!("pw_stream_update_params"),
            stream_dequeue_buffer: sym!("pw_stream_dequeue_buffer"),
            stream_queue_buffer: sym!("pw_stream_queue_buffer"),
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

#[cfg(test)]
pub fn pipewire_available() -> bool {
    pw().is_ok()
}

/// Non-interactive check whether `org.freedesktop.portal.ScreenCast` is reachable on the session bus.
#[allow(dead_code)]
pub fn portal_available() -> bool {
    let Ok(conn) = Connection::session() else {
        return false;
    };
    let Ok(proxy) = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    ) else {
        return false;
    };
    proxy.get_property::<u32>("version").is_ok()
}

// --- Minimal 8-byte-aligned SPA Pod builder & parser ---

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

    fn push_u64(&mut self, v: u64) {
        self.words.push(v as u32);
        self.words.push((v >> 32) as u32);
    }

    fn begin_object(&mut self, obj_type: u32, id: u32) -> usize {
        let size_idx = self.words.len();
        self.push_u32(0); // body size in bytes (patched in end_object)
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
        self.push_u32(20); // choice header(16) + 1 int(4)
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
        self.push_u32(28); // choice header(16) + 3 ints(12)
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
        self.push_u32(40); // choice header(16) + 3 rects(24)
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

    fn prop_dmabuf_modifier(&mut self) {
        self.push_u32(SPA_FORMAT_VIDEO_MODIFIER);
        self.push_u32(SPA_POD_PROP_FLAG_DONT_FIXATE);
        self.push_u32(32); // choice header(16) + 2 longs(16)
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_ENUM);
        self.push_u32(0);
        self.push_u32(8);
        self.push_u32(SPA_TYPE_LONG);
        self.push_u64(0); // linear default
        self.push_u64(DRM_FORMAT_MOD_INVALID); // implicit/driver-chosen modifier
        self.pad8();
    }

    fn as_ptr(&self) -> *const c_void {
        self.words.as_ptr().cast()
    }
}

fn build_enum_format_pod(fps: u32, with_dmabuf_modifier: bool) -> PodBuf {
    let mut b = PodBuf::new();
    let obj = b.begin_object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT);
    b.prop_id(SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
    b.prop_id(SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
    b.prop_enum_ids(
        SPA_FORMAT_VIDEO_FORMAT,
        &[
            SPA_VIDEO_FORMAT_BGRX,
            SPA_VIDEO_FORMAT_BGRX,
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBX,
            SPA_VIDEO_FORMAT_RGBA,
        ],
    );
    if with_dmabuf_modifier {
        b.prop_dmabuf_modifier();
    }
    b.prop_range_rect(SPA_FORMAT_VIDEO_SIZE, (1920, 1080), (1, 1), (7680, 4320));
    b.prop_range_frac(SPA_FORMAT_VIDEO_FRAMERATE, (fps, 1), (0, 1), (240, 1));
    b.end_object(obj);
    b
}

fn build_param_buffers_pod() -> PodBuf {
    let mut b = PodBuf::new();
    let obj = b.begin_object(SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS);
    b.prop_range_int(SPA_PARAM_BUFFERS_BUFFERS, 4, 2, 8);
    let mask = (1 << SPA_DATA_DMABUF) | (1 << SPA_DATA_MEM_FD) | (1 << SPA_DATA_MEM_PTR);
    b.prop_flags_int(SPA_PARAM_BUFFERS_DATA_TYPE, mask);
    b.end_object(obj);
    b
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NegotiatedFormat {
    spa_format: u32,
    width: u32,
    height: u32,
    modifier: u64,
}

impl NegotiatedFormat {
    fn drm_fourcc(&self) -> u32 {
        match self.spa_format {
            SPA_VIDEO_FORMAT_BGRA => u32::from_le_bytes(*b"AR24"),
            SPA_VIDEO_FORMAT_BGRX => u32::from_le_bytes(*b"XR24"),
            SPA_VIDEO_FORMAT_RGBA => u32::from_le_bytes(*b"AB24"),
            SPA_VIDEO_FORMAT_RGBX => u32::from_le_bytes(*b"XB24"),
            _ => u32::from_le_bytes(*b"XR24"),
        }
    }
}

unsafe fn parse_format_pod(pod: *const c_void) -> Option<NegotiatedFormat> {
    if pod.is_null() {
        return None;
    }
    let words = unsafe { std::slice::from_raw_parts(pod.cast::<u32>(), 4) };
    let body_size = words[0] as usize;
    let pod_type = words[1];
    if pod_type != SPA_TYPE_OBJECT || body_size < 8 {
        return None;
    }
    let total_words = (8 + body_size) / 4;
    let data = unsafe { std::slice::from_raw_parts(pod.cast::<u32>(), total_words) };
    let mut fmt = NegotiatedFormat {
        spa_format: SPA_VIDEO_FORMAT_BGRX,
        width: 0,
        height: 0,
        modifier: DRM_FORMAT_MOD_INVALID,
    };
    let mut idx = 4usize; // skip pod(2) + obj_body(2)
    while idx + 4 <= data.len() {
        let key = data[idx];
        let val_size = data[idx + 2] as usize;
        let val_type = data[idx + 3];
        let val_start = idx + 4;
        let val_words = val_size.div_ceil(4);
        if val_start + val_words > data.len() {
            break;
        }
        match (key, val_type) {
            (SPA_FORMAT_VIDEO_FORMAT, SPA_TYPE_ID) if val_words >= 1 => {
                fmt.spa_format = data[val_start];
            }
            (SPA_FORMAT_VIDEO_SIZE, SPA_TYPE_RECTANGLE) if val_words >= 2 => {
                fmt.width = data[val_start];
                fmt.height = data[val_start + 1];
            }
            (SPA_FORMAT_VIDEO_MODIFIER, SPA_TYPE_LONG) if val_words >= 2 => {
                fmt.modifier = u64::from(data[val_start]) | (u64::from(data[val_start + 1]) << 32);
            }
            _ => (),
        }
        let next_bytes = (val_start * 4 + val_size + 7) & !7;
        idx = next_bytes / 4;
    }
    (fmt.width > 0 && fmt.height > 0).then_some(fmt)
}

struct PwDmaLease {
    descriptor: ffi::AVDRMFrameDescriptor,
    fds: Vec<RawFd>,
}

impl Drop for PwDmaLease {
    fn drop(&mut self) {
        for fd in self.fds.drain(..) {
            unsafe {
                libc::close(fd);
            }
        }
    }
}

unsafe extern "C" fn free_pw_dma_lease(opaque: *mut libc::c_void, _: *mut u8) {
    unsafe { drop(Box::from_raw(opaque.cast::<PwDmaLease>())) };
}

struct StreamState {
    stream: *mut c_void,
    format: Mutex<NegotiatedFormat>,
    latest: Mutex<Option<CapturedFrame>>,
    cond: Condvar,
    error: Mutex<Option<String>>,
    stopped: AtomicBool,
}

unsafe impl Send for StreamState {}
unsafe impl Sync for StreamState {}

unsafe extern "C" fn on_state_changed(
    data: *mut c_void,
    _old: c_int,
    state: c_int,
    error: *const c_char,
) {
    let st = unsafe { &*(data as *const StreamState) };
    if state < 0 {
        let msg = if error.is_null() {
            "PipeWire stream error".to_string()
        } else {
            unsafe { CStr::from_ptr(error).to_string_lossy().into_owned() }
        };
        *st.error.lock().unwrap() = Some(msg);
        st.cond.notify_all();
    }
}

unsafe extern "C" fn on_param_changed(data: *mut c_void, id: u32, param: *const c_void) {
    if id != SPA_PARAM_FORMAT || param.is_null() {
        return;
    }
    let st = unsafe { &*(data as *const StreamState) };
    if let Some(fmt) = unsafe { parse_format_pod(param) } {
        *st.format.lock().unwrap() = fmt;
        if let Ok(lib) = pw() {
            let buf_pod = build_param_buffers_pod();
            let mut ptrs = [buf_pod.as_ptr()];
            unsafe {
                let _ = (lib.stream_update_params)(st.stream, ptrs.as_mut_ptr(), 1);
            }
        }
    }
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    let st = unsafe { &*(data as *const StreamState) };
    if st.stopped.load(Ordering::Relaxed) {
        return;
    }
    let Ok(lib) = pw() else { return };
    // Drain to the newest available PipeWire buffer to minimize latency.
    let mut latest_buf: *mut PwBuffer = ptr::null_mut();
    loop {
        let b = unsafe { (lib.stream_dequeue_buffer)(st.stream) };
        if b.is_null() {
            break;
        }
        if !latest_buf.is_null() {
            unsafe {
                (lib.stream_queue_buffer)(st.stream, latest_buf);
            }
        }
        latest_buf = b;
    }
    if latest_buf.is_null() {
        return;
    }
    let fmt = *st.format.lock().unwrap();
    if fmt.width > 0 && fmt.height > 0 {
        let captured = unsafe { extract_pipewire_frame(&*(*latest_buf).buffer, fmt) };
        if let Ok(frame) = captured {
            *st.latest.lock().unwrap() = Some(frame);
            st.cond.notify_one();
        }
    }
    unsafe {
        (lib.stream_queue_buffer)(st.stream, latest_buf);
    }
}

unsafe fn extract_pipewire_frame(buf: &SpaBuffer, fmt: NegotiatedFormat) -> Result<CapturedFrame> {
    ensure!(buf.n_datas >= 1 && !buf.datas.is_null(), "empty spa_buffer");
    let datas = unsafe { std::slice::from_raw_parts(buf.datas, buf.n_datas as usize) };
    let first = &datas[0];
    if first.data_type == SPA_DATA_DMABUF && first.fd >= 0 {
        let mut desc: ffi::AVDRMFrameDescriptor = unsafe { std::mem::zeroed() };
        let mut dup_fds = Vec::new();
        let nb_planes = datas.len().min(4);
        for (i, d) in datas.iter().take(nb_planes).enumerate() {
            let dup = unsafe { libc::fcntl(d.fd as c_int, libc::F_DUPFD_CLOEXEC, 0) };
            ensure!(dup >= 0, "dup PipeWire DMA-BUF fd failed");
            dup_fds.push(dup);
            let chunk = unsafe { &*d.chunk };
            desc.objects[i] = ffi::AVDRMObjectDescriptor {
                fd: dup,
                size: d.maxsize.max(chunk.size) as usize,
                format_modifier: fmt.modifier,
            };
            desc.layers[0].planes[i] = ffi::AVDRMPlaneDescriptor {
                object_index: i as c_int,
                offset: chunk.offset as isize,
                pitch: chunk.stride as isize,
            };
        }
        desc.nb_objects = nb_planes as c_int;
        desc.nb_layers = 1;
        desc.layers[0].format = fmt.drm_fourcc();
        desc.layers[0].nb_planes = nb_planes as c_int;
        let slot_id = first.fd as u64;
        let mut lease = Box::new(PwDmaLease {
            descriptor: desc,
            fds: dup_fds,
        });
        let data_ptr = (&mut lease.descriptor as *mut ffi::AVDRMFrameDescriptor).cast();
        let opaque = Box::into_raw(lease);
        let av_buf = unsafe {
            ffi::av_buffer_create(
                data_ptr,
                std::mem::size_of::<ffi::AVDRMFrameDescriptor>(),
                Some(free_pw_dma_lease),
                opaque.cast(),
                ffi::AV_BUFFER_FLAG_READONLY,
            )
        };
        if av_buf.is_null() {
            unsafe { drop(Box::from_raw(opaque)) };
            bail!("av_buffer_create failed for PipeWire DMA-BUF");
        }
        let mut video = Video::empty();
        video.set_format(Pixel::DRM_PRIME);
        video.set_width(fmt.width);
        video.set_height(fmt.height);
        unsafe {
            (*video.as_mut_ptr()).buf[0] = av_buf;
            (*video.as_mut_ptr()).data[0] = data_ptr;
        }
        return Ok(CapturedFrame::Gpu(GpuFrame {
            frame: video,
            slot_id,
            lease: None,
        }));
    }

    ensure!(
        !first.data.is_null() && !first.chunk.is_null(),
        "PipeWire memory buffer not mapped"
    );
    let chunk = unsafe { &*first.chunk };
    let stride = chunk.stride.max((fmt.width * 4) as i32) as usize;
    let src = unsafe {
        std::slice::from_raw_parts(
            (first.data as *const u8).add(chunk.offset as usize),
            (stride * fmt.height as usize).min(first.maxsize as usize),
        )
    };
    let mut video = Video::new(Pixel::BGRA, fmt.width, fmt.height);
    let dst_stride = video.stride(0);
    let row_bytes = fmt.width as usize * 4;
    let swap_rb = matches!(fmt.spa_format, SPA_VIDEO_FORMAT_RGBA | SPA_VIDEO_FORMAT_RGBX);
    for y in 0..fmt.height as usize {
        if y * stride + row_bytes > src.len() {
            break;
        }
        let srow = &src[y * stride..y * stride + row_bytes];
        let drow = &mut video.data_mut(0)[y * dst_stride..y * dst_stride + row_bytes];
        if swap_rb {
            for (sp, dp) in srow.chunks_exact(4).zip(drow.chunks_exact_mut(4)) {
                dp[0] = sp[2];
                dp[1] = sp[1];
                dp[2] = sp[0];
                dp[3] = 255;
            }
        } else {
            drow.copy_from_slice(srow);
        }
    }
    Ok(CapturedFrame::Cpu(video))
}

struct PortalSession {
    pw_fd: OwnedFd,
    node_id: u32,
}

fn portal_request<'a>(
    conn: &Connection,
    proxy: &Proxy<'_>,
    method: &str,
    token: &'a str,
    mut args: HashMap<&str, Value<'a>>,
    session_handle: Option<&OwnedObjectPath>,
) -> Result<HashMap<String, OwnedValue>> {
    let unique = conn
        .unique_name()
        .context("D-Bus unique name missing")?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    let req_path = format!("/org/freedesktop/portal/desktop/request/{unique}/{token}");
    let req_proxy = Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        req_path.as_str(),
        "org.freedesktop.portal.Request",
    )?;
    let mut signals = req_proxy.receive_signal("Response")?;
    args.insert("handle_token", Value::from(token));
    let _handle: OwnedObjectPath = if let Some(sh) = session_handle {
        proxy.call(method, &(sh, args))?
    } else {
        proxy.call(method, &(args,))?
    };
    let msg = signals
        .next()
        .context("ScreenCast portal Response signal closed")?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize()?;
    ensure!(code == 0, "ScreenCast portal {method} declined/failed (code={code})");
    Ok(results)
}

fn negotiate_screencast_portal() -> Result<PortalSession> {
    let conn = Connection::session().context("connect to session D-Bus for Wayland portal")?;
    let proxy = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    )?;
    let pid = std::process::id();
    let mut create_opts = HashMap::new();
    let sess_token = format!("iroh_view_sess_{pid}");
    create_opts.insert("session_handle_token", Value::from(sess_token.as_str()));
    let created = portal_request(
        &conn,
        &proxy,
        "CreateSession",
        &format!("iroh_view_create_{pid}"),
        create_opts,
        None,
    )?;
    let session_str: String = created
        .get("session_handle")
        .context("portal CreateSession missing session_handle")?
        .try_clone()?
        .try_into()?;
    let session_path = OwnedObjectPath::try_from(session_str)?;

    let mut sel_opts = HashMap::new();
    sel_opts.insert("types", Value::from(3u32)); // MONITOR | WINDOW
    sel_opts.insert("cursor_mode", Value::from(2u32)); // EMBEDDED
    sel_opts.insert("persist_mode", Value::from(2u32));
    portal_request(
        &conn,
        &proxy,
        "SelectSources",
        &format!("iroh_view_select_{pid}"),
        sel_opts,
        Some(&session_path),
    )?;

    let unique = conn
        .unique_name()
        .context("D-Bus unique name missing")?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    let start_token = format!("iroh_view_start_{pid}");
    let req_path = format!("/org/freedesktop/portal/desktop/request/{unique}/{start_token}");
    let req_proxy = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        req_path.as_str(),
        "org.freedesktop.portal.Request",
    )?;
    let mut signals = req_proxy.receive_signal("Response")?;
    let mut start_opts = HashMap::new();
    start_opts.insert("handle_token", Value::from(start_token.as_str()));
    let _req: OwnedObjectPath = proxy.call("Start", &(&session_path, "", start_opts))?;
    let msg = signals
        .next()
        .context("ScreenCast portal Start Response closed")?;
    let (code, started): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize()?;
    ensure!(code == 0, "ScreenCast portal Start declined/failed (code={code})");
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> = started
        .get("streams")
        .context("portal Start returned no streams")?
        .try_clone()?
        .try_into()?;
    let node_id = streams
        .first()
        .map(|(id, _)| *id)
        .context("portal Start returned empty stream list")?;

    let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
    let fd: zbus::zvariant::OwnedFd = proxy.call("OpenPipeWireRemote", &(&session_path, empty_opts))?;
    Ok(PortalSession {
        pw_fd: OwnedFd::from(fd),
        node_id,
    })
}

/// Zero-copy Wayland ScreenCast + PipeWire DMA-BUF capture (with MemFd/MemPtr fallback).
pub struct PipeWireCapture {
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    stream: *mut c_void,
    _hook: Box<SpaHook>,
    _events: Box<PwStreamEvents>,
    state: Arc<StreamState>,
    last_frame: Option<Video>,
    dma_active: bool,
}

unsafe impl Send for PipeWireCapture {}

impl PipeWireCapture {
    pub fn open(fps: u32) -> Result<Self> {
        let lib = pw()?;
        let session = negotiate_screencast_portal()?;
        let state = Arc::new(StreamState {
            stream: ptr::null_mut(),
            format: Mutex::new(NegotiatedFormat::default()),
            latest: Mutex::new(None),
            cond: Condvar::new(),
            error: Mutex::new(None),
            stopped: AtomicBool::new(false),
        });
        unsafe {
            let name = CString::new("iroh-view-pw")?;
            let thread_loop = (lib.thread_loop_new)(name.as_ptr(), ptr::null());
            ensure!(!thread_loop.is_null(), "pw_thread_loop_new failed");
            (lib.thread_loop_lock)(thread_loop);
            let main_loop = (lib.thread_loop_get_loop)(thread_loop);
            let context = (lib.context_new)(main_loop, ptr::null_mut(), 0);
            if context.is_null() {
                (lib.thread_loop_unlock)(thread_loop);
                (lib.thread_loop_destroy)(thread_loop);
                bail!("pw_context_new failed");
            }
            let raw_fd = session.pw_fd.into_raw_fd();
            let core = (lib.context_connect_fd)(context, raw_fd, ptr::null_mut(), 0);
            if core.is_null() {
                libc::close(raw_fd);
                (lib.context_destroy)(context);
                (lib.thread_loop_unlock)(thread_loop);
                (lib.thread_loop_destroy)(thread_loop);
                bail!("pw_context_connect_fd failed");
            }
            let props = (lib.properties_new)(
                c"media.type".as_ptr(),
                c"Video".as_ptr(),
                c"media.category".as_ptr(),
                c"Capture".as_ptr(),
                c"media.role".as_ptr(),
                c"Screen".as_ptr(),
                ptr::null::<c_char>(),
            );
            let stream = (lib.stream_new)(core, c"iroh-view".as_ptr(), props);
            if stream.is_null() {
                (lib.core_disconnect)(core);
                (lib.context_destroy)(context);
                (lib.thread_loop_unlock)(thread_loop);
                (lib.thread_loop_destroy)(thread_loop);
                bail!("pw_stream_new failed");
            }
            // SAFETY: stream pointer is written once before listener callbacks can fire.
            let state_mut = Arc::as_ptr(&state) as *mut StreamState;
            (*state_mut).stream = stream;

            let mut hook = Box::new(std::mem::zeroed::<SpaHook>());
            let events = Box::new(PwStreamEvents {
                version: PW_VERSION_STREAM_EVENTS,
                _pad: 0,
                destroy: None,
                state_changed: Some(on_state_changed),
                control_info: None,
                io_changed: None,
                param_changed: Some(on_param_changed),
                add_buffer: None,
                remove_buffer: None,
                process: Some(on_process),
                drained: None,
                command: None,
                trigger_done: None,
            });
            (lib.stream_add_listener)(
                stream,
                &mut *hook,
                &*events,
                Arc::as_ptr(&state) as *mut c_void,
            );
            let pod_dma = build_enum_format_pod(fps, true);
            let pod_mem = build_enum_format_pod(fps, false);
            let mut params = [pod_dma.as_ptr(), pod_mem.as_ptr()];
            let rc = (lib.stream_connect)(
                stream,
                PW_DIRECTION_INPUT,
                session.node_id,
                PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
                params.as_mut_ptr(),
                params.len() as c_uint,
            );
            ensure!(rc == 0, "pw_stream_connect failed: {rc}");
            (lib.thread_loop_unlock)(thread_loop);
            ensure!(
                (lib.thread_loop_start)(thread_loop) == 0,
                "pw_thread_loop_start failed"
            );

            Ok(Self {
                thread_loop,
                context,
                core,
                stream,
                _hook: hook,
                _events: events,
                state,
                last_frame: None,
                dma_active: true,
            })
        }
    }

    pub fn name(&self) -> &'static str {
        if self.dma_active {
            "Wayland PipeWire DMA-BUF"
        } else {
            "Wayland PipeWire MemFd"
        }
    }

    pub fn frame(&mut self) -> Result<CapturedFrame> {
        if let Some(err) = self.state.error.lock().unwrap().clone() {
            bail!("{err}");
        }
        let mut guard = self.state.latest.lock().unwrap();
        if guard.is_none() {
            let (g, _) = self
                .state
                .cond
                .wait_timeout(guard, Duration::from_millis(20))
                .unwrap();
            guard = g;
        }
        if let Some(frame) = guard.take() {
            match &frame {
                CapturedFrame::Gpu(_) => self.dma_active = true,
                CapturedFrame::Cpu(v) => {
                    self.dma_active = false;
                    let mut clone = Video::empty();
                    unsafe {
                        let _ = ffi::av_frame_ref(clone.as_mut_ptr(), v.as_ptr());
                    }
                    self.last_frame = Some(clone);
                }
            }
            return Ok(frame);
        }
        if let Some(prev) = &self.last_frame {
            let mut clone = Video::empty();
            unsafe {
                ensure!(
                    ffi::av_frame_ref(clone.as_mut_ptr(), prev.as_ptr()) >= 0,
                    "ref cached PipeWire frame failed"
                );
            }
            return Ok(CapturedFrame::Cpu(clone));
        }
        bail!("waiting for first Wayland PipeWire frame")
    }
}

impl Drop for PipeWireCapture {
    fn drop(&mut self) {
        self.state.stopped.store(true, Ordering::Release);
        if let Ok(lib) = pw() {
            unsafe {
                (lib.thread_loop_stop)(self.thread_loop);
                (lib.stream_destroy)(self.stream);
                (lib.core_disconnect)(self.core);
                (lib.context_destroy)(self.context);
                (lib.thread_loop_destroy)(self.thread_loop);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipewire_library_loads_and_spa_pod_round_trips() {
        assert!(
            pipewire_available(),
            "libpipewire-0.3.so.0 should load dynamically on Linux"
        );
        // Build a synthetic SPA_PARAM_Format pod and verify our parser extracts format/size/modifier.
        let mut b = PodBuf::new();
        let obj = b.begin_object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_FORMAT);
        b.prop_id(SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
        b.prop_id(SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
        b.prop_id(SPA_FORMAT_VIDEO_FORMAT, SPA_VIDEO_FORMAT_BGRA);
        b.push_u32(SPA_FORMAT_VIDEO_SIZE);
        b.push_u32(0);
        b.push_u32(8);
        b.push_u32(SPA_TYPE_RECTANGLE);
        b.push_u32(3840);
        b.push_u32(2160);
        b.pad8();
        b.push_u32(SPA_FORMAT_VIDEO_MODIFIER);
        b.push_u32(0);
        b.push_u32(8);
        b.push_u32(SPA_TYPE_LONG);
        b.push_u64(0x0100_0000_0000_0002);
        b.pad8();
        b.end_object(obj);

        let parsed = unsafe { parse_format_pod(b.as_ptr()) }.expect("parse_format_pod failed");
        assert_eq!(parsed.spa_format, SPA_VIDEO_FORMAT_BGRA);
        assert_eq!(parsed.width, 3840);
        assert_eq!(parsed.height, 2160);
        assert_eq!(parsed.modifier, 0x0100_0000_0000_0002);
        assert_eq!(parsed.drm_fourcc(), u32::from_le_bytes(*b"AR24"));

        // Verify EnumFormat and ParamBuffers pods are properly 8-byte aligned.
        let enum_pod = build_enum_format_pod(60, true);
        assert!(enum_pod.words.len().is_multiple_of(2));
        let buf_pod = build_param_buffers_pod();
        assert!(buf_pod.words.len().is_multiple_of(2));
    }
}
