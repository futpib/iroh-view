use crate::protocol::{Input, MAX_SOURCES, Selection, Source};
use anyhow::{Result, bail, ensure};
use glow::HasContext;
use std::{
    collections::HashSet,
    ffi::{CStr, CString},
    path::PathBuf,
    ptr,
    sync::Once,
    time::{Duration, Instant},
};
use x11_dl::{glx, xlib, xrandr, xshm, xtest};

pub fn init() -> Result<()> {
    static INIT: Once = Once::new();
    let x = xlib::Xlib::open()?;
    INIT.call_once(|| unsafe {
        (x.XInitThreads)();
        (x.XSetErrorHandler)(Some(ignore_x_error));
    });
    Ok(())
}

unsafe extern "C" fn ignore_x_error(_: *mut xlib::Display, event: *mut xlib::XErrorEvent) -> i32 {
    if std::env::var_os("IROH_VIEW_TRACE").is_some() {
        unsafe {
            eprintln!(
                "X11 error {} request {}:{} resource {}",
                (*event).error_code,
                (*event).request_code,
                (*event).minor_code,
                (*event).resourceid
            );
        }
    }
    0
}

pub struct Display {
    pub x: xlib::Xlib,
    pub raw: *mut xlib::Display,
    pub screen: i32,
}

impl Display {
    pub fn open() -> Result<Self> {
        let x = xlib::Xlib::open()?;
        let raw = unsafe { (x.XOpenDisplay)(ptr::null()) };
        ensure!(
            !raw.is_null(),
            "cannot open X11 display; check DISPLAY and XAUTHORITY"
        );
        let screen = unsafe { (x.XDefaultScreen)(raw) };
        Ok(Self { x, raw, screen })
    }
    pub fn root(&self) -> u64 {
        unsafe { (self.x.XRootWindow)(self.raw, self.screen) }
    }
    pub fn name(&self) -> String {
        unsafe {
            CStr::from_ptr((self.x.XDisplayString)(self.raw))
                .to_string_lossy()
                .into_owned()
        }
    }
    pub fn atom(&self, name: &str) -> u64 {
        unsafe { (self.x.XInternAtom)(self.raw, CString::new(name).unwrap().as_ptr(), 0) }
    }
    pub fn property(&self, window: u64, name: &str) -> (i32, Vec<u8>) {
        unsafe {
            let (mut actual, mut format, mut len, mut after, mut data) =
                (0, 0, 0, 0, ptr::null_mut());
            let status = (self.x.XGetWindowProperty)(
                self.raw,
                window,
                self.atom(name),
                0,
                65536,
                0,
                xlib::AnyPropertyType as u64,
                &mut actual,
                &mut format,
                &mut len,
                &mut after,
                &mut data,
            );
            if status != 0 || data.is_null() {
                return (0, Vec::new());
            }
            let stride = if format == 32 {
                std::mem::size_of::<libc::c_ulong>()
            } else {
                (format / 8) as usize
            };
            let value = std::slice::from_raw_parts(data, len as usize * stride).to_vec();
            (self.x.XFree)(data.cast());
            (format, value)
        }
    }
    pub fn longs(&self, window: u64, name: &str) -> Vec<u64> {
        let (format, data) = self.property(window, name);
        if format != 32 {
            return Vec::new();
        }
        data.as_chunks::<8>()
            .0
            .iter()
            .map(|b| u64::from_ne_bytes(*b))
            .collect()
    }
    pub fn text(&self, window: u64, name: &str) -> String {
        let (_, bytes) = self.property(window, name);
        String::from_utf8_lossy(&bytes)
            .trim_end_matches('\0')
            .to_string()
    }
    pub fn geometry(&self, window: u64) -> Result<(i32, i32, u32, u32)> {
        unsafe {
            let mut attr: xlib::XWindowAttributes = std::mem::zeroed();
            ensure!(
                (self.x.XGetWindowAttributes)(self.raw, window, &mut attr) != 0,
                "window no longer exists"
            );
            ensure!(attr.map_state == xlib::IsViewable, "window is not mapped");
            let (mut x, mut y, mut child) = (0, 0, 0);
            (self.x.XTranslateCoordinates)(
                self.raw,
                window,
                self.root(),
                0,
                0,
                &mut x,
                &mut y,
                &mut child,
            );
            Ok((x, y, attr.width as u32, attr.height as u32))
        }
    }
    pub fn sources(&self) -> Result<Vec<Source>> {
        let (x, y, width, height) = self.geometry(self.root())?;
        let mut out = vec![Source {
            id: self.root(),
            title: "Full screen layout".into(),
            app: String::new(),
            kind: "layout".into(),
            x,
            y,
            width,
            height,
            parent: None,
        }];
        unsafe {
            if let Ok(randr) = xrandr::Xrandr::open() {
                let mut count = 0;
                let monitors = (randr.XRRGetMonitors)(self.raw, self.root(), 1, &mut count);
                if !monitors.is_null() {
                    for m in std::slice::from_raw_parts(monitors, count as usize) {
                        let name = (self.x.XGetAtomName)(self.raw, m.name);
                        let title = if name.is_null() {
                            format!("monitor-{}", m.name)
                        } else {
                            let s = CStr::from_ptr(name).to_string_lossy().into_owned();
                            (self.x.XFree)(name.cast());
                            s
                        };
                        out.push(Source {
                            id: (1u64 << 63) | m.name,
                            title,
                            app: String::new(),
                            kind: "screen".into(),
                            x: m.x,
                            y: m.y,
                            width: m.width as u32,
                            height: m.height as u32,
                            parent: None,
                        });
                    }
                    (randr.XRRFreeMonitors)(monitors);
                }
            }
        }
        let mut windows = self.longs(self.root(), "_NET_CLIENT_LIST_STACKING");
        if windows.is_empty() {
            unsafe {
                let (mut root, mut parent, mut children, mut n) = (0, 0, ptr::null_mut(), 0);
                if (self.x.XQueryTree)(
                    self.raw,
                    self.root(),
                    &mut root,
                    &mut parent,
                    &mut children,
                    &mut n,
                ) != 0
                    && !children.is_null()
                {
                    windows = std::slice::from_raw_parts(children, n as usize).to_vec();
                    (self.x.XFree)(children.cast());
                }
            }
        }
        // Popups often bypass the window manager and are absent from _NET_CLIENT_LIST.
        unsafe {
            let (mut root, mut parent, mut children, mut n) = (0, 0, ptr::null_mut(), 0);
            if (self.x.XQueryTree)(
                self.raw,
                self.root(),
                &mut root,
                &mut parent,
                &mut children,
                &mut n,
            ) != 0
                && !children.is_null()
            {
                for &w in std::slice::from_raw_parts(children, n as usize) {
                    let mut attr: xlib::XWindowAttributes = std::mem::zeroed();
                    if (self.x.XGetWindowAttributes)(self.raw, w, &mut attr) != 0
                        && attr.override_redirect != 0
                        && !windows.contains(&w)
                    {
                        windows.push(w);
                    }
                }
                (self.x.XFree)(children.cast());
            }
        }
        for window in windows {
            let Ok((x, y, width, height)) = self.geometry(window) else {
                continue;
            };
            if width < 2 || height < 2 {
                continue;
            }
            let mut title = self.text(window, "_NET_WM_NAME");
            if title.is_empty() {
                title = self.text(window, "WM_NAME");
            }
            let class = self.text(window, "WM_CLASS");
            let app = class.split('\0').next_back().unwrap_or("").to_owned();
            if app == "IrohView" {
                continue;
            }
            let parent = self.longs(window, "WM_TRANSIENT_FOR").first().copied();
            out.push(Source {
                id: window,
                title,
                app,
                kind: "window".into(),
                x,
                y,
                width,
                height,
                parent,
            });
        }
        Ok(out)
    }
    pub fn select(&self, selection: &Selection) -> Result<Vec<Source>> {
        let all = self.sources()?;
        let mut selected: Vec<Source> = all
            .iter()
            .filter(|s| match selection {
                Selection::Window(id) => s.id == *id && s.kind == "window",
                Selection::App(app) => s.kind == "window" && s.app.eq_ignore_ascii_case(app),
                Selection::Screen(name) => s.kind == "screen" && s.title == *name,
                Selection::Layout => s.kind == "layout",
            })
            .cloned()
            .collect();
        if matches!(selection, Selection::App(_)) {
            loop {
                let old = selected.len();
                for source in &all {
                    if !selected.iter().any(|s| s.id == source.id)
                        && source
                            .parent
                            .is_some_and(|p| selected.iter().any(|s| s.id == p))
                    {
                        selected.push(source.clone());
                    }
                }
                if selected.len() == old {
                    break;
                }
            }
        }
        ensure!(
            selected.len() <= MAX_SOURCES,
            "more than {MAX_SOURCES} sources selected"
        );
        Ok(selected)
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        unsafe {
            (self.x.XCloseDisplay)(self.raw);
        }
    }
}

pub enum CapturedFrame {
    Gpu(crate::capture_gpu::GpuFrame),
    Cpu(ffmpeg_next::frame::Video),
}

pub struct Capture {
    display: Display,
    source: Source,
    composite: bool,
    pixmap: u64,
    shm: xshm::Xext,
    image: *mut xlib::XImage,
    info: Box<xshm::XShmSegmentInfo>,
    gpu: Option<crate::capture_gpu::Capture>,
    cpu_buffer: Option<ffmpeg_next::frame::Video>,
    mirror_guard: Option<crate::mirror_guard::X11MirrorGuard>,
}

impl Capture {
    pub fn new(source: &Source, gpu: bool, mirror_guard: bool) -> Result<Self> {
        ensure!(
            source.width >= 2
                && source.height >= 2
                && u64::from(source.width) * u64::from(source.height) <= 33_177_600,
            "unsupported capture dimensions"
        );
        let display = Display::open()?;
        let shm = xshm::Xext::open()?;
        let composite = source.kind == "window";
        unsafe {
            let mut pixmap = 0;
            if composite {
                let (mut event, mut error) = (0, 0);
                ensure!(
                    composite::XCompositeQueryExtension(display.raw, &mut event, &mut error) != 0,
                    "XComposite unavailable"
                );
                composite::XCompositeRedirectWindow(display.raw, source.id, 0);
                (display.x.XSync)(display.raw, 0);
                pixmap = composite::XCompositeNameWindowPixmap(display.raw, source.id);
            }
            let mut attr: xlib::XWindowAttributes = std::mem::zeroed();
            let window = if source.kind == "window" {
                source.id
            } else {
                display.root()
            };
            ensure!(
                (display.x.XGetWindowAttributes)(display.raw, window, &mut attr) != 0,
                "window disappeared"
            );
            ensure!(
                (*attr.visual).red_mask == 0xff0000
                    && (*attr.visual).green_mask == 0xff00
                    && (*attr.visual).blue_mask == 0xff,
                "capture requires an 8-bit TrueColor visual"
            );
            let mut info: Box<xshm::XShmSegmentInfo> = Box::new(std::mem::zeroed());
            let image = (shm.XShmCreateImage)(
                display.raw,
                attr.visual,
                attr.depth as u32,
                xlib::ZPixmap,
                ptr::null_mut(),
                &mut *info,
                source.width,
                source.height,
            );
            ensure!(!image.is_null(), "XShmCreateImage failed");
            let size = (*image).bytes_per_line as usize * source.height as usize;
            info.shmid = libc::shmget(libc::IPC_PRIVATE, size, libc::IPC_CREAT | 0o600);
            if info.shmid < 0 {
                (display.x.XDestroyImage)(image);
                bail!("shmget: {}", std::io::Error::last_os_error());
            }
            info.shmaddr = libc::shmat(info.shmid, ptr::null(), 0).cast();
            if info.shmaddr as isize == -1 {
                libc::shmctl(info.shmid, libc::IPC_RMID, ptr::null_mut());
                (display.x.XDestroyImage)(image);
                bail!("shmat failed");
            }
            info.readOnly = 0;
            (*image).data = info.shmaddr;
            (shm.XShmAttach)(display.raw, &mut *info);
            (display.x.XSync)(display.raw, 0);
            libc::shmctl(info.shmid, libc::IPC_RMID, ptr::null_mut());
            let gpu = if gpu && std::env::var("IROH_VIEW_GPU_CAPTURE").as_deref() != Ok("0") {
                let (drawable, x, y) = if composite {
                    (pixmap, 0, 0)
                } else {
                    (display.root(), source.x, source.y)
                };
                match crate::capture_gpu::Capture::new(
                    drawable,
                    x,
                    y,
                    source.width,
                    source.height,
                    attr.depth,
                ) {
                    Ok(capture) => Some(capture),
                    Err(e) => {
                        eprintln!("DRI3 capture unavailable; using MIT-SHM: {e:#}");
                        None
                    }
                }
            } else {
                None
            };
            let mirror_guard = if mirror_guard && pixmap == 0 {
                crate::mirror_guard::Rect::new(source.x, source.y, source.width, source.height)
                    .and_then(|rect| match crate::mirror_guard::X11MirrorGuard::open(rect) {
                        Ok(guard) => Some(guard),
                        Err(e) => {
                            eprintln!("Hall-of-mirrors guard unavailable: {e:#}");
                            None
                        }
                    })
            } else {
                None
            };
            Ok(Self {
                display,
                source: source.clone(),
                composite,
                pixmap,
                shm,
                image,
                info,
                gpu,
                cpu_buffer: None,
                mirror_guard,
            })
        }
    }
    pub fn frame(&mut self) -> Result<CapturedFrame> {
        let empty = crate::mirror_guard::MaskRegions::default();
        let masks = if let Some(guard) = &mut self.mirror_guard {
            let regions = guard.masks();
            let region_count = regions.fills.len();
            if let Some(active) = guard.take_transition() {
                if active {
                    eprintln!(
                        "Hall-of-mirrors guard: masking {region_count} viewer region(s) on {} 0x{:x} (use --no-mirror-guard to disable)",
                        self.source.kind, self.source.id
                    );
                } else {
                    eprintln!(
                        "Hall-of-mirrors guard: cleared on {} 0x{:x}",
                        self.source.kind, self.source.id
                    );
                }
            }
            guard.masks()
        } else {
            &empty
        };
        if let Some(gpu) = &self.gpu {
            match gpu.frame(masks) {
                Ok(frame) => return Ok(CapturedFrame::Gpu(frame)),
                Err(e) => {
                    eprintln!("DRI3 capture failed; using MIT-SHM: {e:#}");
                    self.gpu = None;
                }
            }
        }
        unsafe {
            let (drawable, x, y) = if self.pixmap != 0 {
                (self.pixmap, 0, 0)
            } else {
                (self.display.root(), self.source.x, self.source.y)
            };
            ensure!(
                (self.shm.XShmGetImage)(self.display.raw, drawable, self.image, x, y, !0) != 0,
                "capture source unavailable"
            );
            ensure!(
                (*self.image).bits_per_pixel == 32 && (*self.image).byte_order == xlib::LSBFirst,
                "capture requires 32-bit little-endian pixels"
            );
            let w = self.source.width & !1;
            let h = self.source.height & !1;
            let reuse = self.cpu_buffer.as_mut().is_some_and(|buf| {
                buf.width() == w
                    && buf.height() == h
                    && ffmpeg_next::ffi::av_frame_is_writable(buf.as_mut_ptr()) != 0
            });
            if !reuse {
                self.cpu_buffer = Some(ffmpeg_next::frame::Video::new(
                    ffmpeg_next::format::Pixel::BGRA,
                    w,
                    h,
                ));
            }
            let buf = self.cpu_buffer.as_mut().unwrap();
            let stride = buf.stride(0);
            let src_stride = (*self.image).bytes_per_line as usize;
            let src = std::slice::from_raw_parts(
                (*self.image).data.cast::<u8>(),
                src_stride * h as usize,
            );
            let dst = buf.data_mut(0);
            let row_bytes = w as usize * 4;
            if stride == src_stride {
                dst[..stride * h as usize].copy_from_slice(&src[..stride * h as usize]);
            } else {
                for row in 0..h as usize {
                    dst[row * stride..row * stride + row_bytes]
                        .copy_from_slice(&src[row * src_stride..row * src_stride + row_bytes]);
                }
            }
            crate::mirror_guard::apply_bgra_masks(dst, stride, w, h, masks);
            let mut out = ffmpeg_next::frame::Video::empty();
            ensure!(
                ffmpeg_next::ffi::av_frame_ref(out.as_mut_ptr(), buf.as_ptr()) >= 0,
                "failed to reference capture frame"
            );
            Ok(CapturedFrame::Cpu(out))
        }
    }
    pub fn disable_gpu(&mut self, error: &anyhow::Error) {
        eprintln!("DRI3 capture failed; using MIT-SHM: {error:#}");
        self.gpu = None;
    }
    pub fn name(&self) -> &'static str {
        if self.gpu.is_some() {
            "XComposite/DRI3 (GPU snapshot)"
        } else {
            "XComposite/MIT-SHM (CPU copy)"
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            (self.shm.XShmDetach)(self.display.raw, &mut *self.info);
            (self.display.x.XSync)(self.display.raw, 0);
            (*self.image).data = ptr::null_mut();
            (self.display.x.XDestroyImage)(self.image);
            libc::shmdt(self.info.shmaddr.cast());
            if self.pixmap != 0 {
                (self.display.x.XFreePixmap)(self.display.raw, self.pixmap);
            }
            if self.composite {
                composite::XCompositeUnredirectWindow(self.display.raw, self.source.id, 0);
            }
        }
    }
}

pub struct InputSink {
    display: Display,
    test: xtest::Xf86vmode,
    keys: HashSet<u32>,
    buttons: HashSet<u32>,
}

impl InputSink {
    fn raise_window(&self, window: u64) -> bool {
        let d = &self.display;
        unsafe {
            let mut frame = window;
            for _ in 0..16 {
                let (mut root, mut parent, mut children, mut count) = (0, 0, ptr::null_mut(), 0);
                let found = (d.x.XQueryTree)(
                    d.raw,
                    frame,
                    &mut root,
                    &mut parent,
                    &mut children,
                    &mut count,
                );
                if !children.is_null() {
                    (d.x.XFree)(children.cast());
                }
                if found == 0 {
                    return false;
                }
                if parent == root || parent == 0 {
                    break;
                }
                frame = parent;
            }
            // Raise the WM frame as well as the client before XTest targets the root coordinates.
            (d.x.XRaiseWindow)(d.raw, frame);
            (d.x.XRaiseWindow)(d.raw, window);
            (d.x.XSync)(d.raw, 0);
        }
        true
    }
    pub fn new() -> Result<Self> {
        Ok(Self {
            display: Display::open()?,
            test: xtest::Xf86vmode::open()?,
            keys: HashSet::new(),
            buttons: HashSet::new(),
        })
    }
    pub fn apply(&mut self, input: &Input, sources: &[Source]) {
        unsafe {
            let source_id = match input {
                Input::Motion { source, .. }
                | Input::Button { source, .. }
                | Input::Key { source, .. } => Some(*source),
                Input::ReleaseAll => None,
            };
            let source = source_id.and_then(|id| sources.iter().find(|s| s.id == id));
            if source_id.is_some() && source.is_none() {
                return;
            }
            if let Some(source) = source
                && source.kind == "window"
                && !self.raise_window(source.id)
            {
                return;
            }
            let d = &self.display;
            match input {
                Input::Motion { x, y, .. } => {
                    let s = source.unwrap();
                    (self.test.XTestFakeMotionEvent)(
                        d.raw,
                        d.screen,
                        s.x + x.clamp(&0, &((s.width - 1) as i32)),
                        s.y + y.clamp(&0, &((s.height - 1) as i32)),
                        0,
                    );
                }
                Input::Button { button, down, .. } if (1..=9).contains(button) => {
                    let s = source.unwrap();
                    if *down && s.kind == "window" {
                        (d.x.XSetInputFocus)(
                            d.raw,
                            s.id,
                            xlib::RevertToPointerRoot,
                            xlib::CurrentTime,
                        );
                    }
                    (self.test.XTestFakeButtonEvent)(d.raw, *button, i32::from(*down), 0);
                    if *down {
                        self.buttons.insert(*button);
                    } else {
                        self.buttons.remove(button);
                    }
                }
                Input::Key { keysym, down, .. } => {
                    let s = source.unwrap();
                    if *down && s.kind == "window" {
                        (d.x.XSetInputFocus)(
                            d.raw,
                            s.id,
                            xlib::RevertToPointerRoot,
                            xlib::CurrentTime,
                        );
                    }
                    let code = (d.x.XKeysymToKeycode)(d.raw, *keysym) as u32;
                    if code > 0 {
                        if *down && !self.keys.contains(&code) {
                            let mut keys = [0i8; 32];
                            (d.x.XQueryKeymap)(d.raw, keys.as_mut_ptr());
                            // A local viewer shares the originating device's pressed state.
                            // Re-arm it so the focused source receives a fresh press.
                            if keys[code as usize / 8] & (1 << (code % 8)) != 0 {
                                (self.test.XTestFakeKeyEvent)(d.raw, code, 0, 0);
                            }
                        }
                        (self.test.XTestFakeKeyEvent)(d.raw, code, i32::from(*down), 0);
                        if *down {
                            self.keys.insert(code);
                        } else {
                            self.keys.remove(&code);
                        }
                    }
                }
                Input::ReleaseAll => {
                    for code in self.keys.drain() {
                        (self.test.XTestFakeKeyEvent)(d.raw, code, 0, 0);
                    }
                    for b in self.buttons.drain() {
                        (self.test.XTestFakeButtonEvent)(d.raw, b, 0, 0);
                    }
                }
                _ => (),
            }
            (d.x.XFlush)(d.raw);
        }
    }
}
impl Drop for InputSink {
    fn drop(&mut self) {
        self.apply(&Input::ReleaseAll, &[]);
    }
}

pub struct GlWindow {
    pub display: Display,
    pub gl: glow::Context,
    pub window: u64,
    glx: Option<glx::Glx>,
    pub egl: Option<crate::graphics::Egl>,
    context: glx::GLXContext,
    colormap: u64,
    pub width: u32,
    pub height: u32,
}

impl GlWindow {
    pub fn new(title: &str, class: &str, width: u32, height: u32, x: i32, y: i32) -> Result<Self> {
        if std::env::var("IROH_VIEW_RENDERER").as_deref() != Ok("glx") {
            match Self::new_egl(title, class, width, height, x, y) {
                Ok(window) => return Ok(window),
                Err(e) => eprintln!("EGL unavailable ({e:#}); using GLX"),
            }
        }
        Self::new_glx(title, class, width, height, x, y)
    }
    fn new_egl(title: &str, class: &str, width: u32, height: u32, x: i32, y: i32) -> Result<Self> {
        let display = Display::open()?;
        let (mut egl, visual_id) = crate::graphics::Egl::prepare(display.raw)?;
        unsafe {
            let mut template: xlib::XVisualInfo = std::mem::zeroed();
            template.visualid = visual_id;
            let mut count = 0;
            let visual = (display.x.XGetVisualInfo)(
                display.raw,
                xlib::VisualIDMask,
                &mut template,
                &mut count,
            );
            ensure!(!visual.is_null(), "EGL X11 visual unavailable");
            let created =
                Self::create_native(&display, title, class, (width, height), (x, y), &*visual);
            (display.x.XFree)(visual.cast());
            let (window, colormap) = created?;
            match egl.attach(window) {
                Ok(gl) => {
                    (display.x.XMapWindow)(display.raw, window);
                    (display.x.XFlush)(display.raw);
                    Ok(Self {
                        display,
                        gl,
                        window,
                        glx: None,
                        egl: Some(egl),
                        context: ptr::null_mut(),
                        colormap,
                        width,
                        height,
                    })
                }
                Err(e) => {
                    drop(egl);
                    (display.x.XDestroyWindow)(display.raw, window);
                    (display.x.XFreeColormap)(display.raw, colormap);
                    Err(e)
                }
            }
        }
    }
    fn create_native(
        display: &Display,
        title: &str,
        class: &str,
        size: (u32, u32),
        position: (i32, i32),
        visual: &xlib::XVisualInfo,
    ) -> Result<(u64, u64)> {
        unsafe {
            let colormap = (display.x.XCreateColormap)(
                display.raw,
                display.root(),
                visual.visual,
                xlib::AllocNone,
            );
            let mut attr: xlib::XSetWindowAttributes = std::mem::zeroed();
            attr.colormap = colormap;
            attr.event_mask = xlib::ExposureMask
                | xlib::StructureNotifyMask
                | xlib::KeyPressMask
                | xlib::KeyReleaseMask
                | xlib::ButtonPressMask
                | xlib::ButtonReleaseMask
                | xlib::PointerMotionMask
                | xlib::FocusChangeMask;
            let window = (display.x.XCreateWindow)(
                display.raw,
                display.root(),
                position.0,
                position.1,
                size.0,
                size.1,
                0,
                visual.depth,
                xlib::InputOutput as u32,
                visual.visual,
                xlib::CWColormap | xlib::CWEventMask,
                &mut attr,
            );
            (display.x.XStoreName)(
                display.raw,
                window,
                CString::new(title.replace('\0', ""))?.as_ptr(),
            );
            let class = CString::new(class)?;
            let mut hint = xlib::XClassHint {
                res_name: class.as_ptr().cast_mut(),
                res_class: class.as_ptr().cast_mut(),
            };
            (display.x.XSetClassHint)(display.raw, window, &mut hint);
            let mut delete = display.atom("WM_DELETE_WINDOW");
            (display.x.XSetWMProtocols)(display.raw, window, &mut delete, 1);
            Ok((window, colormap))
        }
    }
    fn new_glx(title: &str, class: &str, width: u32, height: u32, x: i32, y: i32) -> Result<Self> {
        let display = Display::open()?;
        let glx = glx::Glx::open()?;
        unsafe {
            let mut attrs = [
                glx::GLX_RGBA,
                glx::GLX_DOUBLEBUFFER,
                glx::GLX_RED_SIZE,
                8,
                glx::GLX_GREEN_SIZE,
                8,
                glx::GLX_BLUE_SIZE,
                8,
                0,
            ];
            let visual = (glx.glXChooseVisual)(display.raw, display.screen, attrs.as_mut_ptr());
            ensure!(!visual.is_null(), "no OpenGL X11 visual");
            let colormap = (display.x.XCreateColormap)(
                display.raw,
                display.root(),
                (*visual).visual,
                xlib::AllocNone,
            );
            let mut attr: xlib::XSetWindowAttributes = std::mem::zeroed();
            attr.colormap = colormap;
            attr.event_mask = xlib::ExposureMask
                | xlib::StructureNotifyMask
                | xlib::KeyPressMask
                | xlib::KeyReleaseMask
                | xlib::ButtonPressMask
                | xlib::ButtonReleaseMask
                | xlib::PointerMotionMask
                | xlib::FocusChangeMask;
            let window = (display.x.XCreateWindow)(
                display.raw,
                display.root(),
                x,
                y,
                width,
                height,
                0,
                (*visual).depth,
                xlib::InputOutput as u32,
                (*visual).visual,
                xlib::CWColormap | xlib::CWEventMask,
                &mut attr,
            );
            let name = CString::new(title.replace('\0', ""))?;
            (display.x.XStoreName)(display.raw, window, name.as_ptr());
            let class = CString::new(class)?;
            let mut hint = xlib::XClassHint {
                res_name: class.as_ptr().cast_mut(),
                res_class: class.as_ptr().cast_mut(),
            };
            (display.x.XSetClassHint)(display.raw, window, &mut hint);
            let mut delete = display.atom("WM_DELETE_WINDOW");
            (display.x.XSetWMProtocols)(display.raw, window, &mut delete, 1);
            let context = (glx.glXCreateContext)(display.raw, visual, ptr::null_mut(), 1);
            (display.x.XFree)(visual.cast());
            ensure!(!context.is_null(), "OpenGL context creation failed");
            ensure!(
                (glx.glXMakeCurrent)(display.raw, window, context) != 0,
                "cannot activate OpenGL context"
            );
            let gl = glow::Context::from_loader_function(|s| {
                (glx.glXGetProcAddress)(CString::new(s).unwrap().as_ptr().cast())
                    .map_or(ptr::null(), |f| f as *const _)
            });
            if let Some(f) = (glx.glXGetProcAddress)(c"glXSwapIntervalEXT".as_ptr().cast()) {
                let swap: unsafe extern "C" fn(*mut xlib::Display, u64, i32) =
                    std::mem::transmute(f);
                swap(display.raw, window, 0);
            }
            (display.x.XMapWindow)(display.raw, window);
            (display.x.XFlush)(display.raw);
            Ok(Self {
                display,
                gl,
                window,
                glx: Some(glx),
                egl: None,
                context,
                colormap,
                width,
                height,
            })
        }
    }
    pub fn make_current(&self) {
        if let Some(egl) = &self.egl {
            egl.make_current().expect("activate EGL context");
            return;
        }
        unsafe {
            (self.glx.as_ref().unwrap().glXMakeCurrent)(
                self.display.raw,
                self.window,
                self.context,
            );
        }
    }
    pub fn swap(&self) {
        if let Some(egl) = &self.egl {
            egl.swap().expect("present EGL window");
            return;
        }
        unsafe {
            (self.glx.as_ref().unwrap().glXSwapBuffers)(self.display.raw, self.window);
        }
    }
    pub fn connection_fd(&self) -> i32 {
        unsafe { (self.display.x.XConnectionNumber)(self.display.raw) }
    }
    pub fn events(&mut self) -> Vec<xlib::XEvent> {
        let mut events = Vec::new();
        unsafe {
            while (self.display.x.XPending)(self.display.raw) > 0 {
                let mut e: xlib::XEvent = std::mem::zeroed();
                (self.display.x.XNextEvent)(self.display.raw, &mut e);
                if e.get_type() == xlib::ConfigureNotify {
                    self.width = e.configure.width.max(1) as u32;
                    self.height = e.configure.height.max(1) as u32;
                }
                events.push(e);
            }
        }
        events
    }
}

impl Drop for GlWindow {
    fn drop(&mut self) {
        drop(self.egl.take());
        unsafe {
            if let Some(glx) = &self.glx {
                (glx.glXMakeCurrent)(self.display.raw, 0, ptr::null_mut());
                (glx.glXDestroyContext)(self.display.raw, self.context);
            }
            (self.display.x.XDestroyWindow)(self.display.raw, self.window);
            (self.display.x.XFreeColormap)(self.display.raw, self.colormap);
        }
    }
}

pub fn fixture(
    count: u32,
    report: Option<PathBuf>,
    duration: u64,
    parent: Option<u64>,
    stress: bool,
) -> Result<()> {
    ensure!((1..=8).contains(&count), "fixture windows must be 1..8");
    let mut windows = (0..count)
        .map(|i| {
            GlWindow::new_glx(
                &format!("IrohView fixture {i}"),
                if parent.is_some() {
                    "IrohViewDialogFixture"
                } else {
                    "IrohViewFixture"
                },
                640,
                360,
                30 + (i as i32) * 680,
                80,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let patterns = windows
        .iter()
        .map(|window| -> Result<_> {
            if !stress { return Ok(None); }
            window.make_current();
            let gl = &window.gl;
            unsafe {
                let program = gl.create_program().map_err(anyhow::Error::msg)?;
                for (kind, source) in [
                    (glow::VERTEX_SHADER, "#version 130\nvoid main(){vec2 p[3]=vec2[3](vec2(-1,-1),vec2(3,-1),vec2(-1,3));gl_Position=vec4(p[gl_VertexID],0,1);}"),
                    (glow::FRAGMENT_SHADER, "#version 130\nout vec4 color; uniform float phase; void main(){vec2 p=gl_FragCoord.xy+vec2(phase,phase*0.37);vec2 cell=floor(p/64.0);float check=mod(cell.x+cell.y,2.0);vec3 base=vec3(0.08+0.10*check,0.15+0.07*mod(cell.x,5.0),0.22+0.05*mod(cell.y,7.0));float line=step(3.0,mod(p.y,16.0))*step(mod(p.y,16.0),6.0)*step(8.0,mod(p.x,64.0))*step(mod(p.x,64.0),52.0);color=vec4(mix(base,vec3(0.82),line),1);}"),
                ] {
                    let shader = gl.create_shader(kind).map_err(anyhow::Error::msg)?;
                    gl.shader_source(shader, source);
                    gl.compile_shader(shader);
                    ensure!(gl.get_shader_compile_status(shader), "fixture shader: {}", gl.get_shader_info_log(shader));
                    gl.attach_shader(program, shader);
                    gl.delete_shader(shader);
                }
                gl.link_program(program);
                ensure!(gl.get_program_link_status(program), "fixture program: {}", gl.get_program_info_log(program));
                Ok(Some((program, gl.create_vertex_array().map_err(anyhow::Error::msg)?)))
            }
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(parent) = parent {
        for w in &windows {
            unsafe {
                (w.display.x.XSetTransientForHint)(w.display.raw, w.window, parent);
                (w.display.x.XFlush)(w.display.raw);
            }
        }
    }
    let ids: Vec<_> = windows.iter().map(|w| w.window).collect();
    println!("{}", serde_json::json!({"windows": ids}));
    let start = Instant::now();
    let (mut frames, mut keys, mut buttons) = (0u64, 0u64, 0u64);
    while start.elapsed().as_secs() < duration {
        let frame_start = Instant::now();
        for (i, w) in windows.iter_mut().enumerate() {
            w.make_current();
            unsafe {
                w.gl.disable(glow::SCISSOR_TEST);
                w.gl.clear_color(0.05, 0.1 + i as f32 * 0.2, 0.35, 1.0);
                w.gl.clear(glow::COLOR_BUFFER_BIT);
                if let Some((program, vao)) = patterns[i] {
                    w.gl.viewport(0, 0, w.width as i32, w.height as i32);
                    w.gl.use_program(Some(program));
                    w.gl.bind_vertex_array(Some(vao));
                    w.gl.uniform_1_f32(
                        w.gl.get_uniform_location(program, "phase").as_ref(),
                        frames as f32 * 4.0,
                    );
                    w.gl.draw_arrays(glow::TRIANGLES, 0, 3);
                }
                w.gl.enable(glow::SCISSOR_TEST);
                w.gl.scissor((frames as i32 * 5) % 540, 80, 100, 100);
                w.gl.clear_color(0.9, 0.2, 0.1, 1.0);
                w.gl.clear(glow::COLOR_BUFFER_BIT);
                w.gl.disable(glow::SCISSOR_TEST);
            }
            w.swap();
            for e in w.events() {
                match e.get_type() {
                    xlib::KeyPress => keys += 1,
                    xlib::ButtonPress => buttons += 1,
                    xlib::ClientMessage => return Ok(()),
                    _ => (),
                }
            }
        }
        frames += 1;
        if let Some(p) = &report {
            std::fs::write(
                p,
                serde_json::to_vec(
                    &serde_json::json!({"windows":ids,"frames":frames,"keys":keys,"buttons":buttons}),
                )?,
            )?;
        }
        std::thread::sleep(
            Duration::from_secs_f64(1.0 / 60.0).saturating_sub(frame_start.elapsed()),
        );
    }
    Ok(())
}

mod composite {
    use x11_dl::xlib;
    #[link(name = "Xcomposite")]
    unsafe extern "C" {
        pub fn XCompositeQueryExtension(
            display: *mut xlib::Display,
            event: *mut i32,
            error: *mut i32,
        ) -> i32;
        pub fn XCompositeRedirectWindow(display: *mut xlib::Display, window: u64, update: i32);
        pub fn XCompositeNameWindowPixmap(display: *mut xlib::Display, window: u64) -> u64;
        pub fn XCompositeUnredirectWindow(display: *mut xlib::Display, window: u64, update: i32);
    }
}
