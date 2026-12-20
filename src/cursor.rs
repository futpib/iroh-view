use crate::protocol::Source;
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{c_char, c_int, c_short, c_ulong, c_ushort, c_void},
    ptr,
    sync::OnceLock,
};
use x11_dl::xlib;

#[repr(C)]
struct XFixesCursorImage {
    x: c_short,
    y: c_short,
    width: c_ushort,
    height: c_ushort,
    xhot: c_ushort,
    yhot: c_ushort,
    cursor_serial: c_ulong,
    pixels: *mut c_ulong,
    atom: c_ulong,
    name: *const c_char,
}

type FnXFixesQueryExtension =
    unsafe extern "C" fn(*mut xlib::Display, *mut c_int, *mut c_int) -> c_int;
type FnXFixesGetCursorImage = unsafe extern "C" fn(*mut xlib::Display) -> *mut XFixesCursorImage;
type FnXFixesSelectCursorInput = unsafe extern "C" fn(*mut xlib::Display, c_ulong, c_ulong);

const XFIXES_DISPLAY_CURSOR_NOTIFY_MASK: c_ulong = 1;

struct XFixesApi {
    _lib: *mut c_void,
    query_extension: FnXFixesQueryExtension,
    get_cursor_image: FnXFixesGetCursorImage,
    select_cursor_input: Option<FnXFixesSelectCursorInput>,
}

unsafe impl Send for XFixesApi {}
unsafe impl Sync for XFixesApi {}

static XFIXES: OnceLock<Result<XFixesApi, String>> = OnceLock::new();

fn api() -> Result<&'static XFixesApi> {
    let res = XFIXES.get_or_init(|| unsafe {
        let lib = libc::dlopen(
            c"libXfixes.so.3".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        if lib.is_null() {
            return Err("libXfixes.so.3 not found".into());
        }
        let q = libc::dlsym(lib, c"XFixesQueryExtension".as_ptr());
        let g = libc::dlsym(lib, c"XFixesGetCursorImage".as_ptr());
        let s = libc::dlsym(lib, c"XFixesSelectCursorInput".as_ptr());
        if q.is_null() || g.is_null() {
            libc::dlclose(lib);
            return Err("libXfixes.so.3 missing required symbols".into());
        }
        let select_cursor_input = if s.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*mut c_void, FnXFixesSelectCursorInput>(s))
        };
        Ok(XFixesApi {
            _lib: lib,
            query_extension: std::mem::transmute::<*mut c_void, FnXFixesQueryExtension>(q),
            get_cursor_image: std::mem::transmute::<*mut c_void, FnXFixesGetCursorImage>(g),
            select_cursor_input,
        })
    });
    match res {
        Ok(a) => Ok(a),
        Err(e) => anyhow::bail!("{e}"),
    }
}

#[cfg(test)]
pub fn is_available() -> bool {
    api().is_ok()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorShapeData {
    pub width: u16,
    pub height: u16,
    pub xhot: u16,
    pub yhot: u16,
    pub rgba: Vec<u8>,
}

impl CursorShapeData {
    /// 1x1 fully transparent cursor bitmap used when the remote cursor is hidden (or embedded in
    /// the video stream on a capture backend without separate cursor metadata).
    pub fn hidden() -> Self {
        Self {
            width: 1,
            height: 1,
            xhot: 0,
            yhot: 0,
            rgba: vec![0, 0, 0, 0],
        }
    }

    /// Build a `CursorShapeData` from arbitrary source dimensions and per-pixel RGBA lookup,
    /// downsampling cleanly if the cursor exceeds 128x128 so control messages stay compact and
    /// satisfy X11/Wayland native cursor limits.
    pub fn from_pixels(
        src_w: usize,
        src_h: usize,
        xhot: i32,
        yhot: i32,
        mut pixel_rgba: impl FnMut(usize, usize) -> [u8; 4],
    ) -> Self {
        if src_w == 0 || src_h == 0 {
            return Self::hidden();
        }
        let scale = (src_w.max(src_h).div_ceil(128)).max(1);
        let dst_w = src_w.div_ceil(scale);
        let dst_h = src_h.div_ceil(scale);
        let mut rgba = Vec::with_capacity(dst_w * dst_h * 4);
        for y in 0..dst_h {
            let sy = (y * scale).min(src_h - 1);
            for x in 0..dst_w {
                let sx = (x * scale).min(src_w - 1);
                rgba.extend_from_slice(&pixel_rgba(sx, sy));
            }
        }
        let clamped_xhot = (xhot.max(0) as usize / scale).min(dst_w - 1) as u16;
        let clamped_yhot = (yhot.max(0) as usize / scale).min(dst_h - 1) as u16;
        Self {
            width: dst_w as u16,
            height: dst_h as u16,
            xhot: clamped_xhot,
            yhot: clamped_yhot,
            rgba,
        }
    }
}

#[derive(Default)]
pub struct CursorPoll {
    pub shape: Option<CursorShapeData>,
    pub pos: Option<(i32, i32, bool)>,
}

/// Polls the X11 hardware cursor via XFixes (`XFixesGetCursorImage`), emitting shape updates only
/// when the cursor serial changes and position updates only when the pointer moves.
pub struct CursorTracker {
    x: xlib::Xlib,
    display: *mut xlib::Display,
    last_serial: u64,
    last_pos: Option<(i32, i32, bool)>,
}

unsafe impl Send for CursorTracker {}

impl CursorTracker {
    pub fn open() -> Result<Self> {
        Self::open_named(None)
    }

    pub(crate) fn open_named(name: Option<&str>) -> Result<Self> {
        crate::x11::init()?;
        let xfixes = api()?;
        let x = xlib::Xlib::open().context("open libX11 for cursor tracker")?;
        let cname = name.map(std::ffi::CString::new).transpose()?;
        let display = unsafe {
            (x.XOpenDisplay)(cname.as_ref().map_or(ptr::null(), |s| s.as_ptr()))
        };
        ensure!(!display.is_null(), "XOpenDisplay failed for cursor tracker");
        let (mut ev_base, mut err_base) = (0, 0);
        let ok = {
            let _xext = crate::x11::lock_xext();
            unsafe { (xfixes.query_extension)(display, &mut ev_base, &mut err_base) }
        };
        if ok == 0 {
            let _xext = crate::x11::lock_xext();
            unsafe { (x.XCloseDisplay)(display) };
            anyhow::bail!("XFixes extension not available on X server");
        }
        if let Some(select) = xfixes.select_cursor_input {
            let _xext = crate::x11::lock_xext();
            unsafe {
                let root = (x.XDefaultRootWindow)(display);
                select(display, root, XFIXES_DISPLAY_CURSOR_NOTIFY_MASK);
                (x.XFlush)(display);
            }
        }
        Ok(Self {
            x,
            display,
            last_serial: 0,
            last_pos: None,
        })
    }

    /// Force the next poll to resend cursor shape and position (e.g. when sources change).
    pub fn reset(&mut self) {
        self.last_serial = 0;
        self.last_pos = None;
    }

    pub fn poll(&mut self, sources: &[Source]) -> Result<CursorPoll> {
        let xfixes = api()?;
        // Drain any queued XFixesCursorNotify events so the connection buffer never backs up.
        let mut cursor_notified = false;
        unsafe {
            while (self.x.XPending)(self.display) > 0 {
                let mut ev: xlib::XEvent = std::mem::zeroed();
                (self.x.XNextEvent)(self.display, &mut ev);
                cursor_notified = true;
            }
        }
        let img_ptr = {
            let _xext = crate::x11::lock_xext();
            unsafe { (xfixes.get_cursor_image)(self.display) }
        };
        if img_ptr.is_null() {
            return Ok(CursorPoll {
                shape: None,
                pos: None,
            });
        }
        let result = unsafe {
            let img = &*img_ptr;
            let serial = img.cursor_serial as u64;
            let cx = i32::from(img.x);
            let cy = i32::from(img.y);
            let visible = !sources.is_empty()
                && sources.iter().any(|s| {
                    cx >= s.x
                        && cy >= s.y
                        && cx < s.x + s.width as i32
                        && cy < s.y + s.height as i32
                });

            let shape = if serial != self.last_serial || (cursor_notified && self.last_serial == 0)
            {
                self.last_serial = serial;
                if img.width > 0 && img.height > 0 && !img.pixels.is_null() {
                    Some(convert_xfixes_pixels(img))
                } else {
                    Some(CursorShapeData {
                        width: 1,
                        height: 1,
                        xhot: 0,
                        yhot: 0,
                        rgba: vec![0, 0, 0, 0],
                    })
                }
            } else {
                None
            };

            let next_pos = (cx, cy, visible);
            let pos = if self.last_pos != Some(next_pos) || shape.is_some() {
                self.last_pos = Some(next_pos);
                Some(next_pos)
            } else {
                None
            };
            CursorPoll { shape, pos }
        };
        unsafe {
            (self.x.XFree)(img_ptr.cast());
        }
        Ok(result)
    }
}

impl Drop for CursorTracker {
    fn drop(&mut self) {
        let _xext = crate::x11::lock_xext();
        unsafe {
            (self.x.XCloseDisplay)(self.display);
        }
    }
}

/// Convert XFixes premultiplied ARGB (`unsigned long` per pixel) into packed premultiplied RGBA
/// bytes, downsampling cleanly if the cursor exceeds 128x128 so control messages stay compact.
unsafe fn convert_xfixes_pixels(img: &XFixesCursorImage) -> CursorShapeData {
    let src_w = img.width as usize;
    let src_h = img.height as usize;
    let pixels = unsafe { std::slice::from_raw_parts(img.pixels, src_w * src_h) };
    let scale = (src_w.max(src_h).div_ceil(128)).max(1);
    let dst_w = src_w.div_ceil(scale);
    let dst_h = src_h.div_ceil(scale);
    let mut rgba = Vec::with_capacity(dst_w * dst_h * 4);
    for y in 0..dst_h {
        let sy = (y * scale).min(src_h - 1);
        for x in 0..dst_w {
            let sx = (x * scale).min(src_w - 1);
            let px = pixels[sy * src_w + sx] as u32;
            let a = ((px >> 24) & 0xff) as u8;
            let r = ((px >> 16) & 0xff) as u8;
            let g = ((px >> 8) & 0xff) as u8;
            let b = (px & 0xff) as u8;
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }
    CursorShapeData {
        width: dst_w as u16,
        height: dst_h as u16,
        xhot: (img.xhot as usize / scale) as u16,
        yhot: (img.yhot as usize / scale) as u16,
        rgba,
    }
}

/// Convert premultiplied RGBA bytes (from `ServerMessage::CursorShape`) into host-endian
/// premultiplied ARGB32 pixels expected by `XcursorImage.pixels`.
pub fn rgba_to_xcursor_argb(rgba: &[u8]) -> Vec<u32> {
    rgba.chunks_exact(4)
        .map(|p| {
            (u32::from(p[3]) << 24)
                | (u32::from(p[0]) << 16)
                | (u32::from(p[1]) << 8)
                | u32::from(p[2])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xfixes_library_loads_and_converts_argb_pixels() {
        assert!(is_available(), "libXfixes.so.3 should be loadable on Linux");
        let mut raw: Vec<c_ulong> = vec![
            0xFF_AA_55_11, // opaque R=0xAA G=0x55 B=0x11
            0x80_40_20_10, // semi-transparent premultiplied
            0x00_00_00_00, // transparent
            0xFF_FF_FF_FF, // white
        ];
        let img = XFixesCursorImage {
            x: 100,
            y: 200,
            width: 2,
            height: 2,
            xhot: 1,
            yhot: 0,
            cursor_serial: 42,
            pixels: raw.as_mut_ptr(),
            atom: 0,
            name: ptr::null(),
        };
        let converted = unsafe { convert_xfixes_pixels(&img) };
        assert_eq!((converted.width, converted.height), (2, 2));
        assert_eq!((converted.xhot, converted.yhot), (1, 0));
        assert_eq!(
            converted.rgba,
            vec![
                0xAA, 0x55, 0x11, 0xFF, //
                0x40, 0x20, 0x10, 0x80, //
                0x00, 0x00, 0x00, 0x00, //
                0xFF, 0xFF, 0xFF, 0xFF, //
            ]
        );
        assert_eq!(
            rgba_to_xcursor_argb(&converted.rgba),
            vec![0xFF_AA_55_11, 0x80_40_20_10, 0x00_00_00_00, 0xFF_FF_FF_FF]
        );
    }
}
