use crate::protocol::Source;
#[cfg(unix)]
use anyhow::{Context, Result, ensure};
#[cfg(windows)]
use anyhow::Result;
#[cfg(unix)]
use std::{
    ffi::{c_char, c_int, c_short, c_ulong, c_ushort, c_void},
    ptr,
    sync::OnceLock,
};
#[cfg(unix)]
use x11_dl::xlib;

#[cfg(unix)]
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

#[cfg(unix)]
type FnXFixesQueryExtension =
    unsafe extern "C" fn(*mut xlib::Display, *mut c_int, *mut c_int) -> c_int;
#[cfg(unix)]
type FnXFixesGetCursorImage = unsafe extern "C" fn(*mut xlib::Display) -> *mut XFixesCursorImage;
#[cfg(unix)]
type FnXFixesSelectCursorInput = unsafe extern "C" fn(*mut xlib::Display, c_ulong, c_ulong);

#[cfg(unix)]
const XFIXES_DISPLAY_CURSOR_NOTIFY_MASK: c_ulong = 1;

#[cfg(unix)]
struct XFixesApi {
    _lib: *mut c_void,
    query_extension: FnXFixesQueryExtension,
    get_cursor_image: FnXFixesGetCursorImage,
    select_cursor_input: Option<FnXFixesSelectCursorInput>,
}

#[cfg(unix)]
unsafe impl Send for XFixesApi {}
#[cfg(unix)]
unsafe impl Sync for XFixesApi {}

#[cfg(unix)]
static XFIXES: OnceLock<Result<XFixesApi, String>> = OnceLock::new();

#[cfg(unix)]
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

#[cfg(all(unix, test))]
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
#[cfg(unix)]
pub struct CursorTracker {
    x: xlib::Xlib,
    display: *mut xlib::Display,
    last_serial: u64,
    last_pos: Option<(i32, i32, bool)>,
}

#[cfg(unix)]
unsafe impl Send for CursorTracker {}

#[cfg(unix)]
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

#[cfg(unix)]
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
#[cfg(unix)]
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

#[cfg(windows)]
pub struct CursorTracker {
    last_handle: usize,
    last_visible: bool,
    last_pos: Option<(i32, i32, bool)>,
}

#[cfg(windows)]
unsafe impl Send for CursorTracker {}

#[cfg(windows)]
impl CursorTracker {
    pub fn open() -> Result<Self> {
        Ok(Self {
            last_handle: 0,
            last_visible: false,
            last_pos: None,
        })
    }

    pub fn reset(&mut self) {
        self.last_handle = 0;
        self.last_visible = false;
        self.last_pos = None;
    }

    pub fn poll(&mut self, sources: &[Source]) -> Result<CursorPoll> {
        use windows::Win32::{
            Graphics::Gdi::{
                BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS,
                DeleteDC, DeleteObject, GetDIBits, GetObjectW, HGDIOBJ,
            },
            UI::WindowsAndMessaging::{
                CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetIconInfo, HCURSOR, ICONINFO,
            },
        };

        unsafe {
            let mut ci: CURSORINFO = std::mem::zeroed();
            ci.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
            if GetCursorInfo(&mut ci).is_err() {
                return Ok(CursorPoll::default());
            }
            let cx = ci.ptScreenPos.x;
            let cy = ci.ptScreenPos.y;
            let showing = (ci.flags.0 & CURSOR_SHOWING.0) != 0;
            let in_source = !sources.is_empty()
                && sources.iter().any(|s| {
                    cx >= s.x
                        && cy >= s.y
                        && cx < s.x + s.width as i32
                        && cy < s.y + s.height as i32
                });
            let visible = showing && in_source;
            let handle_id = ci.hCursor.0 as usize;

            let shape = if !showing {
                if self.last_visible || self.last_handle != 0 {
                    self.last_visible = false;
                    self.last_handle = 0;
                    Some(CursorShapeData::hidden())
                } else {
                    None
                }
            } else if handle_id != self.last_handle || !self.last_visible {
                self.last_handle = handle_id;
                self.last_visible = true;
                extract_hcursor_shape(ci.hCursor).or_else(|| Some(CursorShapeData::hidden()))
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

            // Helper inside poll scope to keep Win32 imports local.
            unsafe fn extract_hcursor_shape(hcursor: HCURSOR) -> Option<CursorShapeData> {
                if hcursor.is_invalid() {
                    return None;
                }
                let mut info: ICONINFO = unsafe { std::mem::zeroed() };
                if unsafe { GetIconInfo(hcursor.into(), &mut info) }.is_err() {
                    return None;
                }
                struct IconGuard(ICONINFO);
                impl Drop for IconGuard {
                    fn drop(&mut self) {
                        unsafe {
                            if !self.0.hbmColor.is_invalid() {
                                let _ = DeleteObject(HGDIOBJ(self.0.hbmColor.0));
                            }
                            if !self.0.hbmMask.is_invalid() {
                                let _ = DeleteObject(HGDIOBJ(self.0.hbmMask.0));
                            }
                        }
                    }
                }
                let _guard = IconGuard(info);
                let xhot = info.xHotspot as i32;
                let yhot = info.yHotspot as i32;

                let hdc = unsafe { CreateCompatibleDC(None) };
                if hdc.is_invalid() {
                    return None;
                }
                struct DcGuard(windows::Win32::Graphics::Gdi::HDC);
                impl Drop for DcGuard {
                    fn drop(&mut self) {
                        unsafe {
                            let _ = DeleteDC(self.0);
                        }
                    }
                }
                let _dc_guard = DcGuard(hdc);

                if !info.hbmColor.is_invalid() {
                    let mut bm: BITMAP = unsafe { std::mem::zeroed() };
                    if unsafe {
                        GetObjectW(
                            HGDIOBJ(info.hbmColor.0),
                            std::mem::size_of::<BITMAP>() as i32,
                            Some((&mut bm as *mut BITMAP).cast()),
                        )
                    } == 0
                    {
                        return None;
                    }
                    let w = bm.bmWidth.max(0) as usize;
                    let h = bm.bmHeight.abs() as usize;
                    if w == 0 || h == 0 {
                        return None;
                    }
                    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
                    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                    bmi.bmiHeader.biWidth = w as i32;
                    bmi.bmiHeader.biHeight = -(h as i32); // top-down
                    bmi.bmiHeader.biPlanes = 1;
                    bmi.bmiHeader.biBitCount = 32;
                    bmi.bmiHeader.biCompression = BI_RGB.0;
                    let mut color_buf = vec![0u8; w * h * 4];
                    if unsafe {
                        GetDIBits(
                            hdc,
                            info.hbmColor,
                            0,
                            h as u32,
                            Some(color_buf.as_mut_ptr().cast()),
                            &mut bmi,
                            DIB_RGB_COLORS,
                        )
                    } == 0
                    {
                        return None;
                    }
                    let has_alpha = color_buf.chunks_exact(4).any(|p| p[3] != 0);
                    let mut mask_buf = vec![0u8; w * h * 4];
                    let have_mask = !has_alpha
                        && !info.hbmMask.is_invalid()
                        && unsafe {
                            GetDIBits(
                                hdc,
                                info.hbmMask,
                                0,
                                h as u32,
                                Some(mask_buf.as_mut_ptr().cast()),
                                &mut bmi,
                                DIB_RGB_COLORS,
                            )
                        } != 0;

                    return Some(CursorShapeData::from_pixels(w, h, xhot, yhot, |x, y| {
                        let idx = (y * w + x) * 4;
                        let b = color_buf[idx];
                        let g = color_buf[idx + 1];
                        let r = color_buf[idx + 2];
                        let a = if has_alpha {
                            color_buf[idx + 3]
                        } else if have_mask && mask_buf[idx] != 0 {
                            0
                        } else {
                            255
                        };
                        // Premultiply for protocol CursorShapeData (non-premultiplied alpha in GDI).
                        let pr = ((u16::from(r) * u16::from(a) + 127) / 255) as u8;
                        let pg = ((u16::from(g) * u16::from(a) + 127) / 255) as u8;
                        let pb = ((u16::from(b) * u16::from(a) + 127) / 255) as u8;
                        [pr, pg, pb, a]
                    }));
                }

                // Monochrome cursor (AND mask on top half, XOR mask on bottom half of hbmMask).
                if !info.hbmMask.is_invalid() {
                    let mut bm: BITMAP = unsafe { std::mem::zeroed() };
                    if unsafe {
                        GetObjectW(
                            HGDIOBJ(info.hbmMask.0),
                            std::mem::size_of::<BITMAP>() as i32,
                            Some((&mut bm as *mut BITMAP).cast()),
                        )
                    } == 0
                    {
                        return None;
                    }
                    let w = bm.bmWidth.max(0) as usize;
                    let total_h = bm.bmHeight.abs() as usize;
                    let h = total_h / 2;
                    if w == 0 || h == 0 {
                        return None;
                    }
                    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
                    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                    bmi.bmiHeader.biWidth = w as i32;
                    bmi.bmiHeader.biHeight = -(total_h as i32);
                    bmi.bmiHeader.biPlanes = 1;
                    bmi.bmiHeader.biBitCount = 32;
                    bmi.bmiHeader.biCompression = BI_RGB.0;
                    let mut buf = vec![0u8; w * total_h * 4];
                    if unsafe {
                        GetDIBits(
                            hdc,
                            info.hbmMask,
                            0,
                            total_h as u32,
                            Some(buf.as_mut_ptr().cast()),
                            &mut bmi,
                            DIB_RGB_COLORS,
                        )
                    } == 0
                    {
                        return None;
                    }
                    return Some(CursorShapeData::from_pixels(w, h, xhot, yhot, |x, y| {
                        let and_bit = buf[(y * w + x) * 4] != 0;
                        let xor_bit = buf[((y + h) * w + x) * 4] != 0;
                        match (and_bit, xor_bit) {
                            (false, false) => [0, 0, 0, 255],       // opaque black
                            (false, true) => [255, 255, 255, 255],  // opaque white
                            (true, false) => [0, 0, 0, 0],          // transparent
                            (true, true) => [255, 255, 255, 255],   // inverted -> white fallback
                        }
                    }));
                }
                None
            }

            Ok(CursorPoll { shape, pos })
        }
    }
}

/// Convert premultiplied RGBA bytes (from `ServerMessage::CursorShape`) into host-endian
/// premultiplied ARGB32 pixels expected by `XcursorImage.pixels`.
#[cfg(unix)]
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

#[cfg(all(unix, test))]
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
