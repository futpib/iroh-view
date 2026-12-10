use anyhow::{Context, Result, ensure};
use ffmpeg_next::{ffi, format::Pixel, frame::Video};
use std::{os::fd::AsRawFd, sync::Arc};
use x11rb::{
    connection::Connection,
    protocol::{
        dri3::ConnectionExt as _,
        sync::ConnectionExt as _,
        xproto::{ConnectionExt as _, CreateGCAux, ImageOrder, SubwindowMode},
    },
    rust_connection::RustConnection,
    utils::RawFdContainer,
};

struct Slot {
    connection: Arc<RustConnection>,
    pixmap: u32,
    gc: u32,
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
    ) -> Result<Self> {
        let mut slot = Self {
            connection,
            pixmap: 0,
            gc: 0,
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
        let fence = c.generate_id()?;
        c.sync_create_fence(pixmap, fence, true)?.check()?;
        slot.fence = fence;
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
            reply.strides[0] >= u32::from(width) * 4 && u64::from(reply.offsets[0]) < size as u64,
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
        Ok(slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.fence != 0 {
            let _ = self.connection.sync_destroy_fence(self.fence);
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

struct Lease {
    descriptor: ffi::AVDRMFrameDescriptor,
    _slot: Arc<Slot>,
}

unsafe extern "C" fn free_lease(opaque: *mut libc::c_void, _: *mut u8) {
    unsafe { drop(Box::from_raw(opaque.cast::<Lease>())) };
}

pub struct Capture {
    slots: Vec<Arc<Slot>>,
    drawable: u32,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

impl Capture {
    pub fn new(drawable: u64, x: i32, y: i32, width: u32, height: u32, depth: i32) -> Result<Self> {
        ensure!(
            depth == 24 || depth == 32,
            "DRI3 capture requires 24/32-bit depth"
        );
        let (connection, _) = x11rb::connect(None)?;
        ensure!(
            connection.setup().image_byte_order == ImageOrder::LSB_FIRST,
            "DRI3 capture requires little-endian pixels"
        );
        let dri = connection.dri3_query_version(1, 2)?.reply()?;
        ensure!(
            (dri.major_version, dri.minor_version) >= (1, 2),
            "DRI3 1.2 required"
        );
        let sync = connection.sync_initialize(3, 1)?.reply()?;
        ensure!(
            (sync.major_version, sync.minor_version) >= (3, 1),
            "XSync fences required"
        );
        let connection = Arc::new(connection);
        let drawable = drawable.try_into()?;
        let width = (width & !1).try_into()?;
        let height = (height & !1).try_into()?;
        let mut slots = Vec::new();
        for _ in 0..3 {
            slots.push(Arc::new(Slot::new(
                connection.clone(),
                drawable,
                width,
                height,
                depth as u8,
            )?));
        }
        Ok(Self {
            slots,
            drawable,
            x: x.try_into()?,
            y: y.try_into()?,
            width,
            height,
        })
    }
    pub fn frame(&self) -> Result<Video> {
        // A slot remains leased until the GPU consumer has finished reading this snapshot.
        let slot = self
            .slots
            .iter()
            .find(|s| Arc::strong_count(s) == 1)
            .context("GPU capture slots still in use")?;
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
        let reset = c.sync_reset_fence(slot.fence)?;
        let trigger = c.sync_trigger_fence(slot.fence)?;
        let wait = c.sync_await_fence(&[slot.fence])?;
        // XSync's fence waits for rendering, not just X11 request processing.
        c.get_input_focus()?.reply()?;
        copy.check()?;
        reset.check()?;
        trigger.check()?;
        wait.check()?;
        let mut lease = Box::new(Lease {
            descriptor: slot.descriptor,
            _slot: slot.clone(),
        });
        let data = (&mut lease.descriptor as *mut ffi::AVDRMFrameDescriptor).cast();
        let opaque = Box::into_raw(lease);
        let mut frame = Video::empty();
        frame.set_format(Pixel::DRM_PRIME);
        frame.set_width(u32::from(self.width));
        frame.set_height(u32::from(self.height));
        unsafe {
            let buffer = ffi::av_buffer_create(
                data,
                std::mem::size_of::<ffi::AVDRMFrameDescriptor>(),
                Some(free_lease),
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
        Ok(frame)
    }
}
