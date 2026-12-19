use anyhow::{Context, Result, ensure};
use ffmpeg_next::{ffi, format::Pixel, frame::Video};
use std::{
    fs,
    os::fd::AsRawFd,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use x11rb::{
    connection::Connection,
    protocol::{
        dri3::ConnectionExt as _,
        sync::ConnectionExt as _,
        xproto::{
            ConnectionExt as _, CreateGCAux, FillStyle, ImageFormat, ImageOrder, SubwindowMode,
        },
    },
    rust_connection::RustConnection,
    utils::RawFdContainer,
};

static NEXT_SLOT_ID: AtomicU64 = AtomicU64::new(1);

pub const PCI_VENDOR_NVIDIA: u16 = 0x10de;

/// Decide whether X11 DRI3 (`dri3_buffers_from_pixmap`) GPU capture may be used.
///
/// NVIDIA's Xorg DDX driver leaks exported DMA-BUF VRAM inside the Xorg server permanently on
/// every `dri3_buffers_from_pixmap` call (surviving FD close, `FreePixmap`, and client
/// disconnect), so DRI3 GPU capture is disabled by default on NVIDIA Xorg (`0x10de`). NVIDIA Xorg
/// instead uses zero-copy `GLX_EXT_texture_from_pixmap` (`CaptureMode::X11Pixmap`), falling back
/// to leak-free MIT-SHM + CUDA-GL + NVENC if GLX TFP is unavailable.
///
/// Override with `IROH_VIEW_GPU_CAPTURE=0` (always disable GPU capture) or
/// `IROH_VIEW_GPU_CAPTURE=1` (force DRI3 even on NVIDIA Xorg).
pub fn dri3_capture_policy(env: Option<&str>, drm_vendor: Option<u16>) -> Result<(), &'static str> {
    match env.map(str::trim) {
        Some("0") => Err("disabled via IROH_VIEW_GPU_CAPTURE=0"),
        Some("1") => Ok(()),
        _ if drm_vendor == Some(PCI_VENDOR_NVIDIA) => Err(
            "disabled by default on NVIDIA Xorg to avoid NVIDIA Xorg DRI3 VRAM leak (set IROH_VIEW_GPU_CAPTURE=1 to override)",
        ),
        _ => Ok(()),
    }
}

/// Decide whether an NVIDIA NVENC host should open a GLX (`GLX_EXT_texture_from_pixmap`) context
/// for zero-copy X11 pixmap capture instead of headless EGL DMA-BUF import.
///
/// Enabled by default on NVIDIA Xorg (`drm_vendor == Some(0x10de)` when not on Wayland and not
/// using KMS/PipeWire capture). Disabled when `IROH_VIEW_GPU_CAPTURE=0` (CPU MIT-SHM requested)
/// or `IROH_VIEW_GPU_CAPTURE=1` (explicit DRI3 override).
pub fn x11_glx_tfp_policy(
    env_gpu_capture: Option<&str>,
    capture_mode: &str,
    is_wayland: bool,
    drm_vendor: Option<u16>,
) -> bool {
    if is_wayland || matches!(capture_mode, "kms" | "pipewire") {
        return false;
    }
    match env_gpu_capture.map(str::trim) {
        Some("0") | Some("1") => false,
        Some("glx") | Some("tfp") => true,
        _ => drm_vendor == Some(PCI_VENDOR_NVIDIA),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    /// X11 DRI3 (`dri3_buffers_from_pixmap`) DMA-BUF snapshot (Intel/AMD Xorg).
    Dri3,
    /// Pure X11 pixmap snapshot (no DRI3 export) for zero-copy `GLX_EXT_texture_from_pixmap`.
    X11Pixmap,
}

struct Slot {
    id: u64,
    in_use: AtomicBool,
    connection: Arc<RustConnection>,
    pixmap: u32,
    gc: u32,
    mask_gc: u32,
    border_gc: u32,
    badge_gc: u32,
    fence: u32,
    descriptor: ffi::AVDRMFrameDescriptor,
    fds: Vec<RawFdContainer>,
}

impl Slot {
    fn new(
        connection: Arc<RustConnection>,
        drawable: u32,
        width: u16,
        height: u16,
        depth: u8,
        hatch_tile: u32,
        export_dri3: bool,
    ) -> Result<Self> {
        let mut slot = Self {
            id: NEXT_SLOT_ID.fetch_add(1, Ordering::Relaxed),
            in_use: AtomicBool::new(false),
            connection,
            pixmap: 0,
            gc: 0,
            mask_gc: 0,
            border_gc: 0,
            badge_gc: 0,
            fence: 0,
            descriptor: unsafe { std::mem::zeroed() },
            fds: Vec::new(),
        };
        let c = &slot.connection;
        let pixmap = c.generate_id()?;
        c.create_pixmap(depth, pixmap, drawable, width, height)?
            .check()?;
        slot.pixmap = pixmap;
        let gc = c.generate_id()?;
        c.create_gc(
            gc,
            pixmap,
            &CreateGCAux::new()
                .graphics_exposures(0)
                .subwindow_mode(SubwindowMode::INCLUDE_INFERIORS),
        )?
        .check()?;
        slot.gc = gc;
        let border_pixel = if depth == 32 {
            crate::mirror_guard::MASK_BORDER_PIXEL_32
        } else {
            crate::mirror_guard::MASK_BORDER_PIXEL_24
        };
        let mask_gc = c.generate_id()?;
        c.create_gc(
            mask_gc,
            pixmap,
            &CreateGCAux::new()
                .graphics_exposures(0)
                .fill_style(FillStyle::TILED)
                .tile(hatch_tile),
        )?
        .check()?;
        slot.mask_gc = mask_gc;
        let border_gc = c.generate_id()?;
        c.create_gc(
            border_gc,
            pixmap,
            &CreateGCAux::new()
                .graphics_exposures(0)
                .foreground(border_pixel),
        )?
        .check()?;
        slot.border_gc = border_gc;
        let badge_gc = c.generate_id()?;
        c.create_gc(badge_gc, pixmap, &CreateGCAux::new().graphics_exposures(0))?
            .check()?;
        slot.badge_gc = badge_gc;
        let fence = c.generate_id()?;
        c.sync_create_fence(pixmap, fence, true)?.check()?;
        slot.fence = fence;
        if export_dri3 {
            let reply = c.dri3_buffers_from_pixmap(pixmap)?.reply()?;
            ensure!(
                reply.bpp == 32
                    && reply.depth == depth
                    && reply.width == width
                    && reply.height == height,
                "unsupported DRI3 pixmap format"
            );
            ensure!(
                reply.buffers.len() == 1 && reply.strides.len() == 1 && reply.offsets.len() == 1,
                "DRI3 capture requires a single RGB plane"
            );
            let fd = reply.buffers[0].as_raw_fd();
            let size = unsafe { libc::lseek(fd, 0, libc::SEEK_END) };
            ensure!(size > 0, "cannot determine DMA-BUF size");
            unsafe { libc::lseek(fd, 0, libc::SEEK_SET) };
            ensure!(
                reply.strides[0] >= u32::from(width) * 4
                    && u64::from(reply.offsets[0]) < size as u64,
                "invalid DRI3 buffer layout"
            );
            slot.descriptor.nb_objects = 1;
            slot.descriptor.objects[0] = ffi::AVDRMObjectDescriptor {
                fd,
                size: size as usize,
                format_modifier: reply.modifier,
            };
            slot.descriptor.nb_layers = 1;
            let layer = &mut slot.descriptor.layers[0];
            layer.format = u32::from_le_bytes(if depth == 32 { *b"AR24" } else { *b"XR24" });
            layer.nb_planes = 1;
            layer.planes[0] = ffi::AVDRMPlaneDescriptor {
                object_index: 0,
                offset: reply.offsets[0] as isize,
                pitch: reply.strides[0] as isize,
            };
            slot.fds = reply.buffers;
        }
        Ok(slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.fence != 0 {
            let _ = self.connection.sync_destroy_fence(self.fence);
        }
        if self.badge_gc != 0 {
            let _ = self.connection.free_gc(self.badge_gc);
        }
        if self.border_gc != 0 {
            let _ = self.connection.free_gc(self.border_gc);
        }
        if self.mask_gc != 0 {
            let _ = self.connection.free_gc(self.mask_gc);
        }
        if self.gc != 0 {
            let _ = self.connection.free_gc(self.gc);
        }
        if self.pixmap != 0 {
            let _ = self.connection.free_pixmap(self.pixmap);
        }
        let _ = self.connection.flush();
    }
}

/// Keeps the backing DRI3 pixmap and DMA-BUF FD alive while cached hardware surfaces exist.
struct DescriptorHolder {
    descriptor: ffi::AVDRMFrameDescriptor,
    _slot: Arc<Slot>,
}

unsafe extern "C" fn free_holder(opaque: *mut libc::c_void, _: *mut u8) {
    unsafe { drop(Box::from_raw(opaque.cast::<DescriptorHolder>())) };
}

/// Keeps an X11 capture pixmap alive until after any cached `GLXPixmap` bound to it is destroyed.
#[derive(Clone)]
pub struct X11PixmapKeepAlive {
    _slot: Arc<Slot>,
}

/// Marks a capture slot busy until the encoder/converter finishes reading this snapshot.
pub struct SlotLease {
    slot: Arc<Slot>,
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        self.slot.in_use.store(false, Ordering::Release);
    }
}

pub enum GpuFrameData {
    DrmPrime(Video),
    X11Pixmap {
        pixmap: u32,
        depth: u8,
        keep_alive: X11PixmapKeepAlive,
    },
}

pub struct GpuFrame {
    pub data: GpuFrameData,
    pub slot_id: u64,
    pub lease: Option<SlotLease>,
}

impl GpuFrame {
    pub fn dmabuf(frame: Video, slot_id: u64, lease: Option<SlotLease>) -> Self {
        Self {
            data: GpuFrameData::DrmPrime(frame),
            slot_id,
            lease,
        }
    }
}

pub struct Capture {
    mode: CaptureMode,
    connection: Arc<RustConnection>,
    slots: Vec<Arc<Slot>>,
    hatch_tile: u32,
    badge_full: u32,
    badge_compact: u32,
    ui_scale: u32,
    drawable: u32,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    depth: u8,
}

fn upload_bgra_pixmap(
    c: &RustConnection,
    drawable: u32,
    depth: u8,
    width: u16,
    height: u16,
    bgra: &[u8],
) -> Result<u32> {
    let pixmap = c.generate_id()?;
    c.create_pixmap(depth, pixmap, drawable, width, height)?
        .check()?;
    let gc = c.generate_id()?;
    c.create_gc(gc, pixmap, &CreateGCAux::new().graphics_exposures(0))?
        .check()?;
    // Chunk PutImage into <= 64 KB horizontal bands so 2x-4x HiDPI badges never exceed X11's
    // base maximum request length even without BIG-REQUESTS.
    let row_bytes = usize::from(width) * 4;
    let rows_per_chunk = (65_536 / row_bytes.max(1)).max(1).min(usize::from(height));
    let mut y = 0usize;
    while y < usize::from(height) {
        let rows = (usize::from(height) - y).min(rows_per_chunk);
        let start = y * row_bytes;
        let end = start + rows * row_bytes;
        c.put_image(
            ImageFormat::Z_PIXMAP,
            pixmap,
            gc,
            width,
            rows as u16,
            0,
            y as i16,
            0,
            depth,
            &bgra[start..end],
        )?
        .check()?;
        y += rows;
    }
    let _ = c.free_gc(gc);
    Ok(pixmap)
}

impl Drop for Capture {
    fn drop(&mut self) {
        // Drop slots first so their GCs release references to `hatch_tile` before freeing it.
        self.slots.clear();
        for pixmap in [self.badge_compact, self.badge_full, self.hatch_tile] {
            if pixmap != 0 {
                let _ = self.connection.free_pixmap(pixmap);
            }
        }
        let _ = self.connection.flush();
    }
}

impl Capture {
    pub fn new(
        drawable: u64,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        depth: i32,
        ui_scale: u32,
    ) -> Result<Self> {
        Self::new_with_mode(None, drawable, x, y, width, height, depth, ui_scale, CaptureMode::Dri3)
    }

    pub fn new_x11_pixmap(
        drawable: u64,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        depth: i32,
        ui_scale: u32,
    ) -> Result<Self> {
        Self::new_with_mode(
            None,
            drawable,
            x,
            y,
            width,
            height,
            depth,
            ui_scale,
            CaptureMode::X11Pixmap,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_mode(
        display_name: Option<&str>,
        drawable: u64,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        depth: i32,
        ui_scale: u32,
        mode: CaptureMode,
    ) -> Result<Self> {
        ensure!(
            depth == 24 || depth == 32,
            "GPU capture requires 24/32-bit depth"
        );
        let (connection, screen_num) = x11rb::connect(display_name)?;
        let env_gpu_capture = std::env::var("IROH_VIEW_GPU_CAPTURE").ok();
        match mode {
            CaptureMode::Dri3 => {
                let drm_vendor = x11_drm_vendor_on(&connection, screen_num);
                if let Err(reason) = dri3_capture_policy(env_gpu_capture.as_deref(), drm_vendor) {
                    anyhow::bail!("{reason}");
                }
            }
            CaptureMode::X11Pixmap => {
                if env_gpu_capture.as_deref().map(str::trim) == Some("0") {
                    anyhow::bail!("disabled via IROH_VIEW_GPU_CAPTURE=0");
                }
            }
        }
        ensure!(
            connection.setup().image_byte_order == ImageOrder::LSB_FIRST,
            "GPU capture requires little-endian pixels"
        );
        if mode == CaptureMode::Dri3 {
            let dri = connection.dri3_query_version(1, 2)?.reply()?;
            ensure!(
                (dri.major_version, dri.minor_version) >= (1, 2),
                "DRI3 1.2 required"
            );
        }
        let sync = connection.sync_initialize(3, 1)?.reply()?;
        ensure!(
            (sync.major_version, sync.minor_version) >= (3, 1),
            "XSync fences required"
        );
        let connection = Arc::new(connection);
        let drawable = drawable.try_into()?;
        let width = (width & !1).try_into()?;
        let height = (height & !1).try_into()?;
        let depth_u8 = depth as u8;
        let ui_scale = ui_scale.clamp(1, 4);
        let tile_sz = crate::overlay::hatch_tile_size(ui_scale) as u16;
        let hatch_tile = upload_bgra_pixmap(
            &connection,
            drawable,
            depth_u8,
            tile_sz,
            tile_sz,
            &crate::overlay::render_hatch_tile_bgra(ui_scale),
        )?;
        let (full_w, full_h) = crate::overlay::badge_full_size(ui_scale);
        let badge_full = upload_bgra_pixmap(
            &connection,
            drawable,
            depth_u8,
            full_w as u16,
            full_h as u16,
            &crate::overlay::render_mirror_badge_full_bgra(ui_scale),
        )?;
        let (compact_w, compact_h) = crate::overlay::badge_compact_size(ui_scale);
        let badge_compact = upload_bgra_pixmap(
            &connection,
            drawable,
            depth_u8,
            compact_w as u16,
            compact_h as u16,
            &crate::overlay::render_mirror_badge_compact_bgra(ui_scale),
        )?;
        let export_dri3 = mode == CaptureMode::Dri3;
        let mut slots = Vec::new();
        for _ in 0..4 {
            slots.push(Arc::new(Slot::new(
                connection.clone(),
                drawable,
                width,
                height,
                depth_u8,
                hatch_tile,
                export_dri3,
            )?));
        }
        Ok(Self {
            mode,
            connection,
            slots,
            hatch_tile,
            badge_full,
            badge_compact,
            ui_scale,
            drawable,
            x: x.try_into()?,
            y: y.try_into()?,
            width,
            height,
            depth: depth_u8,
        })
    }

    pub fn mode(&self) -> CaptureMode {
        self.mode
    }

    pub fn frame(&self, masks: &crate::mirror_guard::MaskRegions) -> Result<GpuFrame> {
        let slot = self
            .slots
            .iter()
            .find(|s| {
                s.in_use
                    .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
            })
            .context("GPU capture slots still in use")?;
        let lease = SlotLease { slot: slot.clone() };
        let c = &slot.connection;
        let copy = c.copy_area(
            self.drawable,
            slot.pixmap,
            slot.gc,
            self.x,
            self.y,
            0,
            0,
            self.width,
            self.height,
        )?;
        let fill_cookie = if !masks.fills.is_empty() {
            let rects: Vec<_> = masks.fills.iter().filter_map(|r| r.to_x11_rect()).collect();
            if rects.is_empty() {
                None
            } else {
                Some(c.poly_fill_rectangle(slot.pixmap, slot.mask_gc, &rects)?)
            }
        } else {
            None
        };
        let border_cookie = if !masks.borders.is_empty() {
            let rects: Vec<_> = masks
                .borders
                .iter()
                .filter_map(|r| r.to_x11_rect())
                .collect();
            if rects.is_empty() {
                None
            } else {
                Some(c.poly_fill_rectangle(slot.pixmap, slot.border_gc, &rects)?)
            }
        } else {
            None
        };
        let mut badge_cookies = Vec::new();
        for placement in masks.badge_placements(self.ui_scale) {
            let src_pixmap = match placement.kind {
                crate::mirror_guard::BadgeKind::Full => self.badge_full,
                crate::mirror_guard::BadgeKind::Compact => self.badge_compact,
            };
            badge_cookies.push(c.copy_area(
                src_pixmap,
                slot.pixmap,
                slot.badge_gc,
                0,
                0,
                placement.x,
                placement.y,
                placement.width,
                placement.height,
            )?);
        }
        let reset = c.sync_reset_fence(slot.fence)?;
        let trigger = c.sync_trigger_fence(slot.fence)?;
        let wait = c.sync_await_fence(&[slot.fence])?;
        // XSync's fence waits for rendering, not just X11 request processing.
        c.get_input_focus()?.reply()?;
        copy.check()?;
        if let Some(fill) = fill_cookie {
            fill.check()?;
        }
        if let Some(border) = border_cookie {
            border.check()?;
        }
        for badge in badge_cookies {
            badge.check()?;
        }
        reset.check()?;
        trigger.check()?;
        wait.check()?;
        match self.mode {
            CaptureMode::Dri3 => {
                let mut holder = Box::new(DescriptorHolder {
                    descriptor: slot.descriptor,
                    _slot: slot.clone(),
                });
                let data = (&mut holder.descriptor as *mut ffi::AVDRMFrameDescriptor).cast();
                let opaque = Box::into_raw(holder);
                let mut frame = Video::empty();
                frame.set_format(Pixel::DRM_PRIME);
                frame.set_width(u32::from(self.width));
                frame.set_height(u32::from(self.height));
                unsafe {
                    let buffer = ffi::av_buffer_create(
                        data,
                        std::mem::size_of::<ffi::AVDRMFrameDescriptor>(),
                        Some(free_holder),
                        opaque.cast(),
                        ffi::AV_BUFFER_FLAG_READONLY,
                    );
                    if buffer.is_null() {
                        drop(Box::from_raw(opaque));
                        anyhow::bail!("cannot allocate capture frame reference");
                    }
                    (*frame.as_mut_ptr()).buf[0] = buffer;
                    (*frame.as_mut_ptr()).data[0] = data;
                }
                Ok(GpuFrame::dmabuf(frame, slot.id, Some(lease)))
            }
            CaptureMode::X11Pixmap => Ok(GpuFrame {
                data: GpuFrameData::X11Pixmap {
                    pixmap: slot.pixmap,
                    depth: self.depth,
                    keep_alive: X11PixmapKeepAlive {
                        _slot: slot.clone(),
                    },
                },
                slot_id: slot.id,
                lease: Some(lease),
            }),
        }
    }
}

fn x11_drm_vendor_on(connection: &RustConnection, screen_num: usize) -> Option<u16> {
    let root = connection.setup().roots.get(screen_num)?.root;
    let reply = connection.dri3_open(root, 0).ok()?.reply().ok()?;
    let fd = reply.device_fd.as_raw_fd();
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return None;
    }
    let major = libc::major(stat.st_rdev);
    let minor = libc::minor(stat.st_rdev);
    let vendor = fs::read_to_string(format!("/sys/dev/char/{major}:{minor}/device/vendor")).ok()?;
    u16::from_str_radix(vendor.trim().trim_start_matches("0x"), 16).ok()
}

/// Inspect the PCI vendor ID of the GPU backing the active X11 display via DRI3 (if available).
/// Returns e.g. `Some(0x10de)` for NVIDIA, `Some(0x8086)` for Intel, `Some(0x1002)` for AMD.
pub fn x11_drm_vendor() -> Option<u16> {
    let (connection, screen_num) = x11rb::connect(None).ok()?;
    x11_drm_vendor_on(&connection, screen_num)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dri3_capture_policy_disables_nvidia_xorg_by_default_and_honors_overrides() {
        assert!(dri3_capture_policy(None, Some(PCI_VENDOR_NVIDIA)).is_err());
        assert!(dri3_capture_policy(Some("auto"), Some(PCI_VENDOR_NVIDIA)).is_err());
        assert!(dri3_capture_policy(Some("1"), Some(PCI_VENDOR_NVIDIA)).is_ok());
        assert!(dri3_capture_policy(Some("0"), Some(PCI_VENDOR_NVIDIA)).is_err());

        // Intel and AMD Xorg keep DRI3 GPU capture enabled by default.
        assert!(dri3_capture_policy(None, Some(0x8086)).is_ok());
        assert!(dri3_capture_policy(None, Some(0x1002)).is_ok());
        assert!(dri3_capture_policy(None, None).is_ok());
        assert!(dri3_capture_policy(Some("0"), Some(0x8086)).is_err());
        assert!(dri3_capture_policy(Some("0"), Some(0x1002)).is_err());
    }

    #[test]
    fn x11_glx_tfp_policy_selects_nvidia_xorg_without_breaking_other_modes() {
        // Default on NVIDIA Xorg uses GLX-TFP zero-copy.
        assert!(x11_glx_tfp_policy(None, "auto", false, Some(PCI_VENDOR_NVIDIA)));
        assert!(x11_glx_tfp_policy(Some("auto"), "x11", false, Some(PCI_VENDOR_NVIDIA)));
        assert!(x11_glx_tfp_policy(Some("glx"), "auto", false, None));

        // Explicit disable (MIT-SHM) or explicit DRI3 override disables GLX-TFP.
        assert!(!x11_glx_tfp_policy(Some("0"), "auto", false, Some(PCI_VENDOR_NVIDIA)));
        assert!(!x11_glx_tfp_policy(Some("1"), "auto", false, Some(PCI_VENDOR_NVIDIA)));

        // Wayland, KMS, PipeWire, and Intel/AMD Xorg never enable GLX-TFP by default.
        assert!(!x11_glx_tfp_policy(None, "auto", true, Some(PCI_VENDOR_NVIDIA)));
        assert!(!x11_glx_tfp_policy(None, "kms", false, Some(PCI_VENDOR_NVIDIA)));
        assert!(!x11_glx_tfp_policy(None, "pipewire", false, Some(PCI_VENDOR_NVIDIA)));
        assert!(!x11_glx_tfp_policy(None, "auto", false, Some(0x8086)));
        assert!(!x11_glx_tfp_policy(None, "auto", false, Some(0x1002)));
        assert!(!x11_glx_tfp_policy(None, "auto", false, None));
    }

    #[test]
    fn x11_pixmap_capture_works_on_xvfb_without_dri3() {
        use std::process::{Child, Command, Stdio};
        use std::time::Duration;

        struct XvfbGuard {
            child: Child,
            display: String,
        }
        impl Drop for XvfbGuard {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
                let num = self.display.trim_start_matches(':');
                let _ = fs::remove_file(format!("/tmp/.X{num}-lock"));
                let _ = fs::remove_file(format!("/tmp/.X11-unix/X{num}"));
            }
        }

        let mut xvfb = None;
        for d in 220..240 {
            let lock = format!("/tmp/.X{d}-lock");
            if std::path::Path::new(&lock).exists() {
                continue;
            }
            let display = format!(":{d}");
            let Ok(child) = Command::new("Xvfb")
                .args([
                    &display,
                    "-screen",
                    "0",
                    "320x240x24",
                    "-nolisten",
                    "tcp",
                    "-noreset",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                // Xvfb not installed on this machine; skip gracefully.
                return;
            };
            let guard = XvfbGuard {
                child,
                display: display.clone(),
            };
            let mut ready = false;
            for _ in 0..40 {
                if x11rb::connect(Some(&display)).is_ok() {
                    ready = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            if ready {
                xvfb = Some(guard);
                break;
            }
        }
        let Some(xvfb) = xvfb else {
            return;
        };

        let (conn, screen_num) = x11rb::connect(Some(&xvfb.display)).unwrap();
        let root = u64::from(conn.setup().roots[screen_num].root);
        let depth = i32::from(conn.setup().roots[screen_num].root_depth);
        let cap = Capture::new_with_mode(
            Some(&xvfb.display),
            root,
            0,
            0,
            160,
            120,
            depth,
            1,
            CaptureMode::X11Pixmap,
        )
        .expect("X11Pixmap capture should succeed on Xvfb without DRI3");
        assert_eq!(cap.mode(), CaptureMode::X11Pixmap);

        let masks = crate::mirror_guard::MaskRegions::default();
        let mut held = Vec::new();
        for _ in 0..4 {
            let f = cap.frame(&masks).expect("capture X11Pixmap slot");
            assert!(f.slot_id > 0);
            assert!(f.lease.is_some());
            match &f.data {
                GpuFrameData::X11Pixmap {
                    pixmap,
                    depth: d,
                    keep_alive: _,
                } => {
                    assert_ne!(*pixmap, 0);
                    assert_eq!(*d, 24);
                }
                GpuFrameData::DrmPrime(_) => panic!("expected X11Pixmap frame"),
            }
            held.push(f);
        }
        // All 4 slots leased simultaneously -> 5th frame fails cleanly instead of overwriting.
        assert!(cap.frame(&masks).is_err());
        // Dropping one lease frees that slot for reuse.
        held.pop();
        let reused = cap.frame(&masks).expect("freed slot should be reusable");
        assert!(matches!(reused.data, GpuFrameData::X11Pixmap { .. }));
        drop(reused);
        drop(held);
        drop(cap);
    }
}
