use crate::capture_gpu::GpuFrame;
use anyhow::{Context, Result, bail, ensure};
use ffmpeg_next::{ffi, format::Pixel, frame::Video};
use std::{
    ffi::{CStr, c_char, c_int, c_ulong, c_void},
    fs::{File, OpenOptions},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::PathBuf,
    ptr,
    sync::OnceLock,
};

const DRM_DISPLAY_MODE_LEN: usize = 32;
const DRM_PROP_NAME_LEN: usize = 32;

const DRM_CAP_PRIME: u64 = 0x5;
const DRM_CAP_ASYNC_PAGE_FLIP: u64 = 0x7;
const DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP: u64 = 0x15;

const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
const DRM_CLIENT_CAP_ATOMIC: u64 = 3;

const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;
const DRM_MODE_FB_MODIFIERS: u32 = 1 << 1;
const DRM_MODE_PAGE_FLIP_ASYNC: u32 = 0x02;
const DRM_MODE_ATOMIC_NONBLOCK: u32 = 0x0200;

const DRM_CLOEXEC: u32 = libc::O_CLOEXEC as u32;
// _IOW('d', 0x09, struct drm_gem_close) on Linux x86_64/aarch64
const DRM_IOCTL_GEM_CLOSE: c_ulong = 0x4008_6409;

#[repr(C)]
struct DrmGemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
struct DrmModeRes {
    count_fbs: c_int,
    fbs: *mut u32,
    count_crtcs: c_int,
    crtcs: *mut u32,
    count_connectors: c_int,
    connectors: *mut u32,
    count_encoders: c_int,
    encoders: *mut u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
struct DrmModeModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    type_: u32,
    name: [c_char; DRM_DISPLAY_MODE_LEN],
}

#[repr(C)]
struct DrmModeCrtc {
    crtc_id: u32,
    buffer_id: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    mode_valid: c_int,
    mode: DrmModeModeInfo,
    gamma_size: c_int,
}

#[repr(C)]
struct DrmModeFB2 {
    fb_id: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    modifier: u64,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
}

#[repr(C)]
struct DrmModePlaneRes {
    count_planes: u32,
    planes: *mut u32,
}

#[repr(C)]
struct DrmModePlane {
    count_formats: u32,
    formats: *mut u32,
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    crtc_x: u32,
    crtc_y: u32,
    x: u32,
    y: u32,
    possible_crtcs: u32,
    gamma_size: u32,
}

#[repr(C)]
struct DrmModeObjectProperties {
    count_props: u32,
    props: *mut u32,
    prop_values: *mut u64,
}

#[repr(C)]
struct DrmModeProperty {
    prop_id: u32,
    flags: u32,
    name: [c_char; DRM_PROP_NAME_LEN],
    count_values: c_int,
    values: *mut u64,
    count_enums: c_int,
    enums: *mut c_void,
    count_blobs: c_int,
    blob_ids: *mut u32,
}

#[repr(C)]
struct DrmModeAtomicReq {
    _opaque: [u8; 0],
}

struct DrmLib {
    _lib: *mut c_void,
    get_cap: unsafe extern "C" fn(c_int, u64, *mut u64) -> c_int,
    set_client_cap: unsafe extern "C" fn(c_int, u64, u64) -> c_int,
    get_resources: unsafe extern "C" fn(c_int) -> *mut DrmModeRes,
    free_resources: unsafe extern "C" fn(*mut DrmModeRes),
    get_crtc: unsafe extern "C" fn(c_int, u32) -> *mut DrmModeCrtc,
    free_crtc: unsafe extern "C" fn(*mut DrmModeCrtc),
    get_plane_resources: unsafe extern "C" fn(c_int) -> *mut DrmModePlaneRes,
    free_plane_resources: unsafe extern "C" fn(*mut DrmModePlaneRes),
    get_plane: unsafe extern "C" fn(c_int, u32) -> *mut DrmModePlane,
    free_plane: unsafe extern "C" fn(*mut DrmModePlane),
    get_fb2: unsafe extern "C" fn(c_int, u32) -> *mut DrmModeFB2,
    free_fb2: unsafe extern "C" fn(*mut DrmModeFB2),
    prime_handle_to_fd: unsafe extern "C" fn(c_int, u32, u32, *mut c_int) -> c_int,
    prime_fd_to_handle: unsafe extern "C" fn(c_int, c_int, *mut u32) -> c_int,
    add_fb2_with_modifiers: unsafe extern "C" fn(
        c_int,
        u32,
        u32,
        u32,
        *const u32,
        *const u32,
        *const u32,
        *const u64,
        *mut u32,
        u32,
    ) -> c_int,
    rm_fb: unsafe extern "C" fn(c_int, u32) -> c_int,
    object_get_properties: unsafe extern "C" fn(c_int, u32, u32) -> *mut DrmModeObjectProperties,
    free_object_properties: unsafe extern "C" fn(*mut DrmModeObjectProperties),
    get_property: unsafe extern "C" fn(c_int, u32) -> *mut DrmModeProperty,
    free_property: unsafe extern "C" fn(*mut DrmModeProperty),
    atomic_alloc: unsafe extern "C" fn() -> *mut DrmModeAtomicReq,
    atomic_add_property: unsafe extern "C" fn(*mut DrmModeAtomicReq, u32, u32, u64) -> c_int,
    atomic_commit: unsafe extern "C" fn(c_int, *const DrmModeAtomicReq, u32, *mut c_void) -> c_int,
    atomic_free: unsafe extern "C" fn(*mut DrmModeAtomicReq),
}

unsafe impl Send for DrmLib {}
unsafe impl Sync for DrmLib {}

static DRM: OnceLock<Result<DrmLib, String>> = OnceLock::new();

fn drm() -> Result<&'static DrmLib> {
    let res = DRM.get_or_init(|| unsafe {
        let lib = libc::dlopen(c"libdrm.so.2".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
        if lib.is_null() {
            return Err("libdrm.so.2 not found".into());
        }
        macro_rules! sym {
            ($name:literal) => {{
                let p = libc::dlsym(lib, concat!($name, "\0").as_ptr().cast());
                if p.is_null() {
                    libc::dlclose(lib);
                    return Err(format!("libdrm.so.2 missing {}", $name));
                }
                std::mem::transmute(p)
            }};
        }
        Ok(DrmLib {
            _lib: lib,
            get_cap: sym!("drmGetCap"),
            set_client_cap: sym!("drmSetClientCap"),
            get_resources: sym!("drmModeGetResources"),
            free_resources: sym!("drmModeFreeResources"),
            get_crtc: sym!("drmModeGetCrtc"),
            free_crtc: sym!("drmModeFreeCrtc"),
            get_plane_resources: sym!("drmModeGetPlaneResources"),
            free_plane_resources: sym!("drmModeFreePlaneResources"),
            get_plane: sym!("drmModeGetPlane"),
            free_plane: sym!("drmModeFreePlane"),
            get_fb2: sym!("drmModeGetFB2"),
            free_fb2: sym!("drmModeFreeFB2"),
            prime_handle_to_fd: sym!("drmPrimeHandleToFD"),
            prime_fd_to_handle: sym!("drmPrimeFDToHandle"),
            add_fb2_with_modifiers: sym!("drmModeAddFB2WithModifiers"),
            rm_fb: sym!("drmModeRmFB"),
            object_get_properties: sym!("drmModeObjectGetProperties"),
            free_object_properties: sym!("drmModeFreeObjectProperties"),
            get_property: sym!("drmModeGetProperty"),
            free_property: sym!("drmModeFreeProperty"),
            atomic_alloc: sym!("drmModeAtomicAlloc"),
            atomic_add_property: sym!("drmModeAtomicAddProperty"),
            atomic_commit: sym!("drmModeAtomicCommit"),
            atomic_free: sym!("drmModeAtomicFree"),
        })
    });
    match res {
        Ok(d) => Ok(d),
        Err(e) => bail!("{e}"),
    }
}

fn close_gem_handle(fd: RawFd, handle: u32) {
    if handle == 0 {
        return;
    }
    let mut arg = DrmGemClose { handle, pad: 0 };
    unsafe {
        let _ = libc::ioctl(fd, DRM_IOCTL_GEM_CLOSE, &mut arg);
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct CrtcInfo {
    pub crtc_id: u32,
    pub fb_id: u32,
    pub width: u32,
    pub height: u32,
    pub vrefresh: u32,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct DrmCardInfo {
    pub path: PathBuf,
    pub prime_export: bool,
    pub async_page_flip: bool,
    pub atomic_async_page_flip: bool,
    pub crtcs: Vec<CrtcInfo>,
}

/// Enumerate `/dev/dri/card*` devices and report their active CRTCs and async scanout capabilities.
pub fn probe_cards() -> Result<Vec<DrmCardInfo>> {
    let lib = drm()?;
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/dev/dri") else {
        return Ok(out);
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("card"))
        })
        .collect();
    paths.sort();

    for path in paths {
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path)
            .or_else(|_| File::open(&path))
        else {
            continue;
        };
        let fd = file.as_raw_fd();
        let mut prime = 0u64;
        let mut async_flip = 0u64;
        let mut atomic_async = 0u64;
        unsafe {
            let _ = (lib.get_cap)(fd, DRM_CAP_PRIME, &mut prime);
            let _ = (lib.get_cap)(fd, DRM_CAP_ASYNC_PAGE_FLIP, &mut async_flip);
            let _ = (lib.get_cap)(fd, DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP, &mut atomic_async);
        }
        let mut crtcs = Vec::new();
        let res = unsafe { (lib.get_resources)(fd) };
        if !res.is_null() {
            unsafe {
                let ids = std::slice::from_raw_parts((*res).crtcs, (*res).count_crtcs.max(0) as usize);
                for &crtc_id in ids {
                    let c = (lib.get_crtc)(fd, crtc_id);
                    if !c.is_null() {
                        if (*c).mode_valid != 0 && (*c).width > 0 && (*c).height > 0 {
                            crtcs.push(CrtcInfo {
                                crtc_id,
                                fb_id: (*c).buffer_id,
                                width: (*c).width,
                                height: (*c).height,
                                vrefresh: (*c).mode.vrefresh,
                            });
                        }
                        (lib.free_crtc)(c);
                    }
                }
                (lib.free_resources)(res);
            }
        }
        out.push(DrmCardInfo {
            path,
            prime_export: (prime & 2) != 0,
            async_page_flip: async_flip != 0,
            atomic_async_page_flip: atomic_async != 0,
            crtcs,
        });
    }
    Ok(out)
}

struct KmsFrameLease {
    descriptor: ffi::AVDRMFrameDescriptor,
    _fds: Vec<OwnedFd>,
}

fn dmabuf_inode_slot(fd: RawFd) -> u64 {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } == 0 && st.st_ino != 0 {
        st.st_ino
    } else {
        0
    }
}

unsafe extern "C" fn free_kms_lease(opaque: *mut libc::c_void, _: *mut u8) {
    unsafe { drop(Box::from_raw(opaque.cast::<KmsFrameLease>())) };
}

/// Zero-copy KMS/DRM CRTC framebuffer capture (`drmModeGetFB2` + `drmPrimeHandleToFD`),
/// matching Sunshine's `kmsgrab.cpp`. Requires `CAP_SYS_ADMIN` (or DRM master) on Linux.
pub struct KmsCapture {
    file: File,
    crtc_id: u32,
}

impl KmsCapture {
    pub fn open(expected_width: u32, expected_height: u32) -> Result<Self> {
        let lib = drm()?;
        let cards = probe_cards()?;
        for card in cards {
            let Some(crtc) = card
                .crtcs
                .iter()
                .find(|c| {
                    c.fb_id != 0
                        && (expected_width == 0
                            || (c.width == expected_width && c.height == expected_height))
                })
                .or_else(|| card.crtcs.iter().find(|c| c.fb_id != 0))
            else {
                continue;
            };
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&card.path)
                .or_else(|_| File::open(&card.path))
                .with_context(|| format!("open {}", card.path.display()))?;
            // Verify drmModeGetFB2 access right away so unprivileged hosts fall back cleanly.
            let fb = unsafe { (lib.get_fb2)(file.as_raw_fd(), crtc.fb_id) };
            if fb.is_null() {
                continue;
            }
            let has_handle = unsafe { (*fb).handles[0] != 0 };
            unsafe {
                for &h in &(*fb).handles {
                    close_gem_handle(file.as_raw_fd(), h);
                }
                (lib.free_fb2)(fb);
            }
            if !has_handle {
                continue;
            }
            return Ok(Self {
                file,
                crtc_id: crtc.crtc_id,
            });
        }
        bail!(
            "KMS capture unavailable (requires an active CRTC and CAP_SYS_ADMIN for drmModeGetFB2)"
        )
    }

    pub fn capture(&mut self) -> Result<GpuFrame> {
        let lib = drm()?;
        let fd = self.file.as_raw_fd();
        let crtc = unsafe { (lib.get_crtc)(fd, self.crtc_id) };
        ensure!(!crtc.is_null(), "drmModeGetCrtc failed");
        let fb_id = unsafe { (*crtc).buffer_id };
        unsafe { (lib.free_crtc)(crtc) };
        ensure!(fb_id != 0, "KMS CRTC has no active framebuffer");

        let fb = unsafe { (lib.get_fb2)(fd, fb_id) };
        ensure!(
            !fb.is_null(),
            "drmModeGetFB2({fb_id}) failed (CAP_SYS_ADMIN required)"
        );

        let result = (|| -> Result<GpuFrame> {
            unsafe {
                let fb_ref = &*fb;
                ensure!(fb_ref.handles[0] != 0, "KMS FB2 returned null GEM handle");
                let mut desc: ffi::AVDRMFrameDescriptor = std::mem::zeroed();
                let mut fds: Vec<OwnedFd> = Vec::new();
                let mut unique_handles: Vec<(u32, c_int)> = Vec::new();
                let mut nb_planes = 0usize;

                for plane in 0..4 {
                    let handle = fb_ref.handles[plane];
                    if handle == 0 {
                        break;
                    }
                    let obj_idx = if let Some(pos) =
                        unique_handles.iter().position(|(h, _)| *h == handle)
                    {
                        pos
                    } else {
                        let mut prime_fd = -1;
                        let rc = (lib.prime_handle_to_fd)(fd, handle, DRM_CLOEXEC, &mut prime_fd);
                        ensure!(rc == 0 && prime_fd >= 0, "drmPrimeHandleToFD failed: {rc}");
                        let owned = OwnedFd::from_raw_fd(prime_fd);
                        let raw_fd = owned.as_raw_fd();
                        let size = libc::lseek(raw_fd, 0, libc::SEEK_END);
                        libc::lseek(raw_fd, 0, libc::SEEK_SET);
                        let idx = unique_handles.len();
                        unique_handles.push((handle, raw_fd));
                        fds.push(owned);
                        desc.objects[idx] = ffi::AVDRMObjectDescriptor {
                            fd: raw_fd,
                            size: size.max(i64::from(fb_ref.pitches[plane]) * i64::from(fb_ref.height))
                                as usize,
                            format_modifier: if (fb_ref.flags & DRM_MODE_FB_MODIFIERS) != 0 {
                                fb_ref.modifier
                            } else {
                                0x00ff_ffff_ffff_ffff
                            },
                        };
                        idx
                    };
                    desc.layers[0].planes[plane] = ffi::AVDRMPlaneDescriptor {
                        object_index: obj_idx as c_int,
                        offset: fb_ref.offsets[plane] as isize,
                        pitch: fb_ref.pitches[plane] as isize,
                    };
                    nb_planes += 1;
                }
                desc.nb_objects = unique_handles.len() as c_int;
                desc.nb_layers = 1;
                desc.layers[0].format = fb_ref.pixel_format;
                desc.layers[0].nb_planes = nb_planes as c_int;

                // Key surface caches by kernel dma_buf inode rather than reusable DRM FB IDs so
                // recreated framebuffers never hit stale cached VAAPI/EGL surfaces.
                let slot_id = fds
                    .first()
                    .map(|f| dmabuf_inode_slot(f.as_raw_fd()))
                    .unwrap_or(0);
                let mut lease = Box::new(KmsFrameLease {
                    descriptor: desc,
                    _fds: fds,
                });
                let data = (&mut lease.descriptor as *mut ffi::AVDRMFrameDescriptor).cast();
                let opaque = Box::into_raw(lease);
                let buf = ffi::av_buffer_create(
                    data,
                    std::mem::size_of::<ffi::AVDRMFrameDescriptor>(),
                    Some(free_kms_lease),
                    opaque.cast(),
                    ffi::AV_BUFFER_FLAG_READONLY,
                );
                if buf.is_null() {
                    drop(Box::from_raw(opaque));
                    bail!("av_buffer_create failed for KMS frame");
                }
                let mut video = Video::empty();
                video.set_format(Pixel::DRM_PRIME);
                video.set_width(fb_ref.width);
                video.set_height(fb_ref.height);
                (*video.as_mut_ptr()).buf[0] = buf;
                (*video.as_mut_ptr()).data[0] = data;

                Ok(GpuFrame {
                    frame: video,
                    slot_id,
                    lease: None,
                })
            }
        })();

        unsafe {
            let mut closed = [0u32; 4];
            let mut n = 0;
            for &h in &(*fb).handles {
                if h != 0 && !closed[..n].contains(&h) {
                    close_gem_handle(fd, h);
                    closed[n] = h;
                    n += 1;
                }
            }
            (lib.free_fb2)(fb);
        }
        result
    }
}

struct PresentedFb {
    fb_id: u32,
    handles: Vec<u32>,
}

/// Direct KMS/DRM atomic scanout presenter (`DRM_MODE_PAGE_FLIP_ASYNC` when supported),
/// presenting VAAPI-exported DMA-BUF frames directly to a CRTC primary plane with zero compositor
/// or OpenGL overhead (matching Moonlight's `drm.cpp`).
#[allow(dead_code)]
pub struct DrmPresenter {
    file: File,
    crtc_id: u32,
    plane_id: u32,
    prop_fb_id: u32,
    prop_crtc_id: u32,
    prop_src_x: u32,
    prop_src_y: u32,
    prop_src_w: u32,
    prop_src_h: u32,
    prop_crtc_x: u32,
    prop_crtc_y: u32,
    prop_crtc_w: u32,
    prop_crtc_h: u32,
    crtc_w: u32,
    crtc_h: u32,
    atomic_async: bool,
    current_fb: Option<PresentedFb>,
}

#[allow(dead_code)]
impl DrmPresenter {
    pub fn open() -> Result<Self> {
        let lib = drm()?;
        let cards = probe_cards()?;
        for card in cards {
            let Some(crtc) = card.crtcs.first() else {
                continue;
            };
            let Ok(file) = OpenOptions::new().read(true).write(true).open(&card.path) else {
                continue;
            };
            let fd = file.as_raw_fd();
            unsafe {
                if (lib.set_client_cap)(fd, DRM_CLIENT_CAP_UNIVERSAL_PLANES, 1) != 0 {
                    continue;
                }
                if (lib.set_client_cap)(fd, DRM_CLIENT_CAP_ATOMIC, 1) != 0 {
                    continue;
                }
                let pres = (lib.get_plane_resources)(fd);
                if pres.is_null() {
                    continue;
                }
                let plane_ids =
                    std::slice::from_raw_parts((*pres).planes, (*pres).count_planes as usize);
                let mut found = None;
                for &pid in plane_ids {
                    let plane = (lib.get_plane)(fd, pid);
                    if plane.is_null() {
                        continue;
                    }
                    let matches = (*plane).crtc_id == crtc.crtc_id;
                    (lib.free_plane)(plane);
                    if matches {
                        if let Some(props) = find_plane_props(lib, fd, pid) {
                            found = Some((pid, props));
                            break;
                        }
                    }
                }
                (lib.free_plane_resources)(pres);
                if let Some((plane_id, props)) = found {
                    return Ok(Self {
                        file,
                        crtc_id: crtc.crtc_id,
                        plane_id,
                        prop_fb_id: props[0],
                        prop_crtc_id: props[1],
                        prop_src_x: props[2],
                        prop_src_y: props[3],
                        prop_src_w: props[4],
                        prop_src_h: props[5],
                        prop_crtc_x: props[6],
                        prop_crtc_y: props[7],
                        prop_crtc_w: props[8],
                        prop_crtc_h: props[9],
                        crtc_w: crtc.width,
                        crtc_h: crtc.height,
                        atomic_async: card.atomic_async_page_flip,
                        current_fb: None,
                    });
                }
            }
        }
        bail!("direct KMS/DRM atomic scanout unavailable (requires DRM master on a Linux VT)")
    }

    pub fn supports_async_flip(&self) -> bool {
        self.atomic_async
    }

    pub fn size(&self) -> (u32, u32) {
        (self.crtc_w.max(1), self.crtc_h.max(1))
    }

    pub fn present_dmabuf(&mut self, dma: &Video) -> Result<()> {
        let lib = drm()?;
        let fd = self.file.as_raw_fd();
        ensure!(dma.format() == Pixel::DRM_PRIME, "expected DRM_PRIME frame");
        let w = dma.width();
        let h = dma.height();
        unsafe {
            let desc = &*(*dma.as_ptr()).data[0].cast::<ffi::AVDRMFrameDescriptor>();
            ensure!(desc.nb_layers >= 1 && desc.nb_objects >= 1, "empty DRM frame");
            let mut handles = [0u32; 4];
            let mut pitches = [0u32; 4];
            let mut offsets = [0u32; 4];
            let mut mods = [0u64; 4];
            let mut imported_handles = Vec::new();
            let mut plane_idx = 0usize;
            for layer in &desc.layers[..desc.nb_layers as usize] {
                for p in &layer.planes[..layer.nb_planes as usize] {
                    if plane_idx >= 4 {
                        break;
                    }
                    let obj = &desc.objects[p.object_index as usize];
                    let mut hnd = 0u32;
                    let rc = (lib.prime_fd_to_handle)(fd, obj.fd, &mut hnd);
                    if rc != 0 || hnd == 0 {
                        for prev_hnd in imported_handles {
                            close_gem_handle(fd, prev_hnd);
                        }
                        bail!("drmPrimeFDToHandle failed: {rc}");
                    }
                    if !imported_handles.contains(&hnd) {
                        imported_handles.push(hnd);
                    }
                    handles[plane_idx] = hnd;
                    pitches[plane_idx] = p.pitch as u32;
                    offsets[plane_idx] = p.offset as u32;
                    mods[plane_idx] = obj.format_modifier;
                    plane_idx += 1;
                }
            }
            let fourcc = if desc.nb_layers == 2
                && desc.layers[0].format == u32::from_le_bytes(*b"R16 ")
            {
                u32::from_le_bytes(*b"P010")
            } else if desc.nb_layers == 2 {
                u32::from_le_bytes(*b"NV12")
            } else {
                desc.layers[0].format
            };
            let mut fb_id = 0u32;
            let use_mods = mods[0] != 0x00ff_ffff_ffff_ffff;
            let rc = (lib.add_fb2_with_modifiers)(
                fd,
                w,
                h,
                fourcc,
                handles.as_ptr(),
                pitches.as_ptr(),
                offsets.as_ptr(),
                if use_mods { mods.as_ptr() } else { ptr::null() },
                &mut fb_id,
                if use_mods { DRM_MODE_FB_MODIFIERS } else { 0 },
            );
            if rc != 0 {
                for hnd in imported_handles {
                    close_gem_handle(fd, hnd);
                }
                bail!("drmModeAddFB2WithModifiers failed: {rc}");
            }

            let req = (lib.atomic_alloc)();
            if req.is_null() {
                (lib.rm_fb)(fd, fb_id);
                for hnd in imported_handles {
                    close_gem_handle(fd, hnd);
                }
                bail!("drmModeAtomicAlloc failed");
            }
            (lib.atomic_add_property)(req, self.plane_id, self.prop_fb_id, u64::from(fb_id));
            (lib.atomic_add_property)(req, self.plane_id, self.prop_crtc_id, u64::from(self.crtc_id));
            (lib.atomic_add_property)(req, self.plane_id, self.prop_src_x, 0);
            (lib.atomic_add_property)(req, self.plane_id, self.prop_src_y, 0);
            (lib.atomic_add_property)(req, self.plane_id, self.prop_src_w, u64::from(w) << 16);
            (lib.atomic_add_property)(req, self.plane_id, self.prop_src_h, u64::from(h) << 16);
            (lib.atomic_add_property)(req, self.plane_id, self.prop_crtc_x, 0);
            (lib.atomic_add_property)(req, self.plane_id, self.prop_crtc_y, 0);
            (lib.atomic_add_property)(req, self.plane_id, self.prop_crtc_w, u64::from(self.crtc_w));
            (lib.atomic_add_property)(req, self.plane_id, self.prop_crtc_h, u64::from(self.crtc_h));

            let mut flags = DRM_MODE_ATOMIC_NONBLOCK;
            if self.atomic_async {
                flags |= DRM_MODE_PAGE_FLIP_ASYNC;
            }
            let mut commit_rc = (lib.atomic_commit)(fd, req, flags, ptr::null_mut());
            if commit_rc != 0 && self.atomic_async {
                // Fall back to regular non-blocking atomic flip if async flip is rejected for YUV.
                self.atomic_async = false;
                commit_rc =
                    (lib.atomic_commit)(fd, req, DRM_MODE_ATOMIC_NONBLOCK, ptr::null_mut());
            }
            (lib.atomic_free)(req);
            if commit_rc != 0 {
                (lib.rm_fb)(fd, fb_id);
                for hnd in imported_handles {
                    close_gem_handle(fd, hnd);
                }
                bail!("drmModeAtomicCommit failed: {commit_rc}");
            }

            if let Some(prev) = self.current_fb.replace(PresentedFb {
                fb_id,
                handles: imported_handles,
            }) {
                (lib.rm_fb)(fd, prev.fb_id);
                for hnd in prev.handles {
                    close_gem_handle(fd, hnd);
                }
            }
        }
        Ok(())
    }
}

impl Drop for DrmPresenter {
    fn drop(&mut self) {
        if let Ok(lib) = drm() {
            let fd = self.file.as_raw_fd();
            if let Some(prev) = self.current_fb.take() {
                unsafe {
                    (lib.rm_fb)(fd, prev.fb_id);
                }
                for hnd in prev.handles {
                    close_gem_handle(fd, hnd);
                }
            }
        }
    }
}

unsafe fn find_plane_props(lib: &DrmLib, fd: RawFd, plane_id: u32) -> Option<[u32; 10]> {
    let props = unsafe { (lib.object_get_properties)(fd, plane_id, DRM_MODE_OBJECT_PLANE) };
    if props.is_null() {
        return None;
    }
    let wanted = [
        "FB_ID", "CRTC_ID", "SRC_X", "SRC_Y", "SRC_W", "SRC_H", "CRTC_X", "CRTC_Y", "CRTC_W",
        "CRTC_H",
    ];
    let mut found = [0u32; 10];
    unsafe {
        let ids = std::slice::from_raw_parts((*props).props, (*props).count_props as usize);
        for &pid in ids {
            let p = (lib.get_property)(fd, pid);
            if p.is_null() {
                continue;
            }
            let name = CStr::from_ptr((*p).name.as_ptr()).to_str().unwrap_or("");
            for (idx, w) in wanted.iter().enumerate() {
                if name == *w {
                    found[idx] = pid;
                }
            }
            (lib.free_property)(p);
        }
        (lib.free_object_properties)(props);
    }
    if found.iter().all(|&id| id != 0) {
        Some(found)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libdrm_loads_and_probes_cards_safely() {
        let cards = probe_cards().expect("libdrm.so.2 should load and probe /dev/dri/card*");
        for c in &cards {
            eprintln!(
                "DRM card {}: prime={} async_flip={} atomic_async={} active_crtcs={}",
                c.path.display(),
                c.prime_export,
                c.async_page_flip,
                c.atomic_async_page_flip,
                c.crtcs.len(),
            );
        }
    }
}
