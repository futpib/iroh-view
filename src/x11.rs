use crate::protocol::{Input, MAX_SOURCES, Selection, Source, StreamStatus, TouchPhase};
use anyhow::{Result, bail, ensure};
use glow::HasContext;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::{CStr, CString},
    path::PathBuf,
    ptr,
    sync::{Mutex, Once},
    time::{Duration, Instant},
};
use x11_dl::{glx, xcursor, xinput, xinput2, xlib, xrandr, xshm, xtest};

pub(crate) fn lock_xext() -> std::sync::MutexGuard<'static, ()> {
    static XEXT_LOCK: Mutex<()> = Mutex::new(());
    XEXT_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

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

type DpmsQueryFn = unsafe extern "C" fn(*mut xlib::Display, *mut i32, *mut i32) -> i32;
type DpmsCapableFn = unsafe extern "C" fn(*mut xlib::Display) -> i32;
type DpmsInfoFn = unsafe extern "C" fn(*mut xlib::Display, *mut u16, *mut u8) -> i32;
type DpmsForceLevelFn = unsafe extern "C" fn(*mut xlib::Display, u16) -> i32;

struct DpmsFns {
    query: DpmsQueryFn,
    capable: DpmsCapableFn,
    info: DpmsInfoFn,
    force_level: DpmsForceLevelFn,
}

pub(crate) fn parse_xft_dpi(resources: &str) -> Option<f32> {
    for line in resources.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.eq_ignore_ascii_case("xft.dpi") || key.eq_ignore_ascii_case("*dpi") {
            if let Ok(dpi) = value.trim().parse::<f32>()
                && dpi.is_finite()
                && (48.0..=600.0).contains(&dpi)
            {
                return Some(dpi);
            }
        }
    }
    None
}

fn env_toolkit_scale() -> Option<f32> {
    for var in ["GDK_SCALE", "QT_SCALE_FACTOR"] {
        if let Ok(raw) = std::env::var(var)
            && let Ok(v) = raw.trim().parse::<f32>()
            && v.is_finite()
            && v > 0.0
        {
            return Some(v);
        }
    }
    if let Ok(raw) = std::env::var("QT_FONT_DPI")
        && let Ok(dpi) = raw.trim().parse::<f32>()
        && dpi.is_finite()
        && (48.0..=600.0).contains(&dpi)
    {
        return Some(dpi / 96.0);
    }
    None
}

/// Compute integer refresh rate (Hz, clamped to 1..=240) from XRandR `XRRModeInfo` timings,
/// matching `xrandr(1)` handling of `RR_Interlace` (0x10) and `RR_DoubleScan` (0x20).
pub(crate) fn xrr_mode_refresh_hz(
    dot_clock: u64,
    h_total: u32,
    v_total: u32,
    mode_flags: u64,
) -> Option<u32> {
    if dot_clock == 0 || h_total == 0 || v_total == 0 {
        return None;
    }
    let mut v = f64::from(v_total);
    if (mode_flags & 0x20) != 0 {
        // RR_DoubleScan
        v *= 2.0;
    }
    if (mode_flags & 0x10) != 0 {
        // RR_Interlace
        v /= 2.0;
    }
    let hz = (dot_clock as f64) / (f64::from(h_total) * v);
    if hz.is_finite() && (1.0..=480.0).contains(&hz) {
        Some((hz.round() as u32).clamp(1, crate::protocol::MAX_FPS))
    } else {
        None
    }
}

pub struct Display {
    pub x: xlib::Xlib,
    pub raw: *mut xlib::Display,
    pub screen: i32,
    is_default_display: bool,
}

impl Display {
    pub fn open() -> Result<Self> {
        Self::open_named(None)
    }
    pub(crate) fn open_named(name: Option<&str>) -> Result<Self> {
        init()?;
        let x = xlib::Xlib::open()?;
        let cname = name.map(CString::new).transpose()?;
        let raw = unsafe {
            (x.XOpenDisplay)(cname.as_ref().map_or(ptr::null(), |s| s.as_ptr()))
        };
        ensure!(
            !raw.is_null(),
            "cannot open X11 display; check DISPLAY and XAUTHORITY"
        );
        let screen = unsafe { (x.XDefaultScreen)(raw) };
        Ok(Self {
            x,
            raw,
            screen,
            is_default_display: name.is_none(),
        })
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
    pub fn create_rgba_cursor(
        &self,
        width: u16,
        height: u16,
        xhot: u16,
        yhot: u16,
        rgba: &[u8],
    ) -> Result<u64> {
        ensure!(
            width > 0
                && height > 0
                && width <= 128
                && height <= 128
                && rgba.len() == usize::from(width) * usize::from(height) * 4,
            "invalid cursor bitmap dimensions"
        );
        let xc = xcursor::Xcursor::open()?;
        let argb = crate::cursor::rgba_to_xcursor_argb(rgba);
        unsafe {
            let img = (xc.XcursorImageCreate)(i32::from(width), i32::from(height));
            ensure!(!img.is_null(), "XcursorImageCreate returned null");
            (*img).xhot = u32::from(xhot).min(u32::from(width) - 1);
            (*img).yhot = u32::from(yhot).min(u32::from(height) - 1);
            (*img).delay = 0;
            ptr::copy_nonoverlapping(argb.as_ptr(), (*img).pixels, argb.len());
            let cursor = (xc.XcursorImageLoadCursor)(self.raw, img);
            (xc.XcursorImageDestroy)(img);
            ensure!(cursor != 0, "XcursorImageLoadCursor failed");
            Ok(cursor)
        }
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
            ensure!(
                attr.class == xlib::InputOutput && attr.depth > 0 && !attr.visual.is_null(),
                "window is not drawable"
            );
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

    /// Query root-relative `(x, y, width, height)` for an existing InputOutput window even when
    /// currently unmapped/minimized.
    fn raw_geometry(&self, window: u64) -> Option<(i32, i32, u32, u32)> {
        unsafe {
            let mut attr: xlib::XWindowAttributes = std::mem::zeroed();
            if (self.x.XGetWindowAttributes)(self.raw, window, &mut attr) == 0
                || attr.class != xlib::InputOutput
            {
                return None;
            }
            let (mut x, mut y, mut child) = (0, 0, 0);
            if (self.x.XTranslateCoordinates)(
                self.raw,
                window,
                self.root(),
                0,
                0,
                &mut x,
                &mut y,
                &mut child,
            ) == 0
            {
                return None;
            }
            Some((x, y, attr.width.max(0) as u32, attr.height.max(0) as u32))
        }
    }

    /// Return true if EWMH `_NET_WM_STATE` marks the window hidden/shaded or ICCCM `WM_STATE`
    /// marks it `IconicState` (3) or `WithdrawnState` (0) even if a compositing WM keeps it mapped.
    fn is_window_hidden_state(&self, window: u64) -> bool {
        let hidden = self.atom("_NET_WM_STATE_HIDDEN");
        let shaded = self.atom("_NET_WM_STATE_SHADED");
        let net_states = self.longs(window, "_NET_WM_STATE");
        if net_states.iter().any(|&a| a == hidden || a == shaded) {
            return true;
        }
        let wm_state = self.longs(window, "WM_STATE");
        matches!(wm_state.first().copied(), Some(0 | 3))
    }

    /// Clamp a RandR monitor rectangle to the X11 root framebuffer `(0, 0, root_w, root_h)`.
    /// On normal Xorg/Xwayland setups every active monitor lies inside the root window so this is
    /// a no-op; on Xvfb versions whose RandR extension reports a hardcoded default `1280x1024`
    /// monitor despite a smaller `-screen 0` root geometry (e.g. `1280x720` or `640x480`), clamping
    /// keeps monitor geometry, lock-screen coverage checks, window maximize, and XShm/XGetImage
    /// capture bounds consistent with the real root framebuffer.
    fn clamp_monitor_to_root(
        mx: i32,
        my: i32,
        mw: i32,
        mh: i32,
        root_w: u32,
        root_h: u32,
    ) -> Option<(i32, i32, u32, u32)> {
        if mw <= 0 || mh <= 0 || root_w == 0 || root_h == 0 {
            return None;
        }
        let x0 = i64::from(mx).max(0);
        let y0 = i64::from(my).max(0);
        let x1 = (i64::from(mx) + i64::from(mw)).min(i64::from(root_w));
        let y1 = (i64::from(my) + i64::from(mh)).min(i64::from(root_h));
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some((x0 as i32, y0 as i32, (x1 - x0) as u32, (y1 - y0) as u32))
    }

    fn display_bounds(&self, all_sources: Option<&[Source]>) -> Vec<(i32, i32, u32, u32)> {
        if let Some(sources) = all_sources {
            let screens: Vec<(i32, i32, u32, u32)> = sources
                .iter()
                .filter(|s| s.kind == "screen" && s.width > 0 && s.height > 0)
                .map(|s| (s.x, s.y, s.width, s.height))
                .collect();
            if !screens.is_empty() {
                return screens;
            }
            if let Some(layout) = sources.iter().find(|s| s.kind == "layout") {
                return vec![(layout.x, layout.y, layout.width, layout.height)];
            }
        }
        unsafe {
            let root_w = (self.x.XDisplayWidth)(self.raw, self.screen).max(1) as u32;
            let root_h = (self.x.XDisplayHeight)(self.raw, self.screen).max(1) as u32;
            let mut rects = Vec::new();
            if let Ok(randr) = xrandr::Xrandr::open() {
                let _xext = lock_xext();
                let mut count = 0;
                let monitors = (randr.XRRGetMonitors)(self.raw, self.root(), 1, &mut count);
                if !monitors.is_null() {
                    for m in std::slice::from_raw_parts(monitors, count.max(0) as usize) {
                        if let Some(clamped) =
                            Self::clamp_monitor_to_root(m.x, m.y, m.width, m.height, root_w, root_h)
                        {
                            rects.push(clamped);
                        }
                    }
                    (randr.XRRFreeMonitors)(monitors);
                }
            }
            if !rects.is_empty() {
                return rects;
            }
            vec![(0, 0, root_w, root_h)]
        }
    }
    /// Map each connected XRandR `RROutput` ID to its active CRTC refresh rate in Hz.
    /// Caller must hold `lock_xext()`.
    unsafe fn xrandr_output_refresh_map(&self, randr: &xrandr::Xrandr) -> HashMap<u64, u32> {
        let mut out = HashMap::new();
        let res = unsafe { (randr.XRRGetScreenResourcesCurrent)(self.raw, self.root()) };
        if res.is_null() {
            return out;
        }
        unsafe {
            let modes = if (*res).nmode > 0 && !(*res).modes.is_null() {
                std::slice::from_raw_parts((*res).modes, (*res).nmode as usize)
            } else {
                &[]
            };
            let mut mode_hz: HashMap<u64, u32> = HashMap::with_capacity(modes.len());
            for mode in modes {
                if let Some(hz) = xrr_mode_refresh_hz(
                    mode.dotClock,
                    mode.hTotal,
                    mode.vTotal,
                    mode.modeFlags,
                ) {
                    mode_hz.insert(mode.id, hz);
                }
            }
            let crtcs = if (*res).ncrtc > 0 && !(*res).crtcs.is_null() {
                std::slice::from_raw_parts((*res).crtcs, (*res).ncrtc as usize)
            } else {
                &[]
            };
            let mut crtc_hz: HashMap<u64, u32> = HashMap::with_capacity(crtcs.len());
            for &crtc in crtcs {
                let info = (randr.XRRGetCrtcInfo)(self.raw, res, crtc);
                if info.is_null() {
                    continue;
                }
                if (*info).mode != 0
                    && let Some(&hz) = mode_hz.get(&(*info).mode)
                {
                    crtc_hz.insert(crtc, hz);
                }
                (randr.XRRFreeCrtcInfo)(info);
            }
            let outputs = if (*res).noutput > 0 && !(*res).outputs.is_null() {
                std::slice::from_raw_parts((*res).outputs, (*res).noutput as usize)
            } else {
                &[]
            };
            for &output in outputs {
                let info = (randr.XRRGetOutputInfo)(self.raw, res, output);
                if info.is_null() {
                    continue;
                }
                if (*info).crtc != 0
                    && let Some(&hz) = crtc_hz.get(&(*info).crtc)
                {
                    out.insert(output, hz);
                }
                (randr.XRRFreeOutputInfo)(info);
            }
            (randr.XRRFreeScreenResources)(res);
        }
        out
    }

    /// Probe the active X11 monitor's refresh rate (Hz), preferring the monitor under the pointer,
    /// then the primary monitor, then the highest connected monitor refresh rate.
    pub fn preferred_refresh_hz(&self) -> Option<u32> {
        let monitors = self.monitors().ok()?;
        let ptr_pos = unsafe {
            let (mut root_ret, mut child_ret) = (0u64, 0u64);
            let (mut rx, mut ry, mut wx, mut wy) = (0, 0, 0, 0);
            let mut mask = 0u32;
            ((self.x.XQueryPointer)(
                self.raw,
                self.root(),
                &mut root_ret,
                &mut child_ret,
                &mut rx,
                &mut ry,
                &mut wx,
                &mut wy,
                &mut mask,
            ) != 0)
                .then_some((rx, ry))
        };
        if let Some((px, py)) = ptr_pos
            && let Some(hz) = monitors.iter().find_map(|m| {
                let inside = px >= m.x
                    && py >= m.y
                    && px < m.x.saturating_add(m.width as i32)
                    && py < m.y.saturating_add(m.height as i32);
                inside.then_some(m.refresh_hz).flatten()
            })
        {
            return Some(hz);
        }
        monitors
            .iter()
            .find(|m| m.primary)
            .and_then(|m| m.refresh_hz)
            .or_else(|| monitors.iter().filter_map(|m| m.refresh_hz).max())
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
            primary: false,
            refresh_hz: None,
        }];
        let mut screen_rects: Vec<(i32, i32, u32, u32, bool, Option<u32>)> = Vec::new();
        unsafe {
            if let Ok(randr) = xrandr::Xrandr::open() {
                let _xext = lock_xext();
                let output_hz = self.xrandr_output_refresh_map(&randr);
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
                        let mon_outputs = if m.noutput > 0 && !m.outputs.is_null() {
                            std::slice::from_raw_parts(m.outputs, m.noutput as usize)
                        } else {
                            &[]
                        };
                        let refresh_hz = mon_outputs
                            .iter()
                            .filter_map(|o| output_hz.get(o).copied())
                            .max();
                        let Some((mx, my, mw, mh)) =
                            Self::clamp_monitor_to_root(m.x, m.y, m.width, m.height, width, height)
                        else {
                            continue;
                        };
                        screen_rects.push((
                            mx,
                            my,
                            mw,
                            mh,
                            m.primary != 0,
                            refresh_hz,
                        ));
                        out.push(Source {
                            id: (1u64 << 63) | m.name,
                            title,
                            app: String::new(),
                            kind: "screen".into(),
                            x: mx,
                            y: my,
                            width: mw,
                            height: mh,
                            parent: None,
                            primary: m.primary != 0,
                            refresh_hz,
                        });
                    }
                    (randr.XRRFreeMonitors)(monitors);
                }
            }
        }
        let max_monitor_hz = screen_rects.iter().filter_map(|s| s.5).max();
        let primary_monitor_hz = screen_rects
            .iter()
            .find(|s| s.4)
            .and_then(|s| s.5)
            .or(max_monitor_hz);
        out[0].refresh_hz = max_monitor_hz;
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
        let visible_bounds: Vec<(i32, i32, u32, u32)> = if !screen_rects.is_empty() {
            screen_rects
                .iter()
                .map(|&(mx, my, mw, mh, _, _)| (mx, my, mw, mh))
                .collect()
        } else {
            vec![(x, y, width, height)]
        };
        for window in windows {
            let Ok((x, y, width, height)) = self.geometry(window) else {
                continue;
            };
            if width < 2 || height < 2 {
                continue;
            }
            if self.is_window_hidden_state(window) {
                continue;
            }
            if !crate::protocol::rect_intersects_any(x, y, width, height, &visible_bounds) {
                continue;
            }
            let mut title = self.text(window, "_NET_WM_NAME");
            if title.is_empty() {
                title = self.text(window, "WM_NAME");
            }
            let class = self.text(window, "WM_CLASS");
            let app = class.split('\0').next_back().unwrap_or("").to_owned();
            if app == "IrohView"
                || crate::protocol::match_screen_locker(&class, &title, None).is_some()
            {
                continue;
            }
            let parent = self.longs(window, "WM_TRANSIENT_FOR").first().copied();
            let cx = i64::from(x) + i64::from(width) / 2;
            let cy = i64::from(y) + i64::from(height) / 2;
            let win_hz = screen_rects
                .iter()
                .find_map(|&(mx, my, mw, mh, _, hz)| {
                    (cx >= i64::from(mx)
                        && cy >= i64::from(my)
                        && cx < i64::from(mx) + i64::from(mw)
                        && cy < i64::from(my) + i64::from(mh))
                    .then_some(hz)
                    .flatten()
                })
                .or(primary_monitor_hz);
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
                primary: false,
                refresh_hz: win_hz,
            });
        }
        Ok(out)
    }
    /// Return all connected RandR monitors sorted deterministically left-to-right, top-to-bottom.
    pub fn monitors(&self) -> Result<Vec<Source>> {
        let mut monitors: Vec<Source> = self
            .sources()?
            .into_iter()
            .filter(|s| s.kind == "screen")
            .collect();
        monitors.sort_by(|a, b| (a.x, a.y, &a.title).cmp(&(b.x, b.y, &b.title)));
        Ok(monitors)
    }

    #[cfg(test)]
    pub fn select(&self, selection: &Selection) -> Result<Vec<Source>> {
        let all = self.sources()?;
        Self::select_from(&all, selection)
    }

    fn select_from(all: &[Source], selection: &Selection) -> Result<Vec<Source>> {
        let mut selected: Vec<Source> = match selection {
            Selection::App(app) => {
                let win_indices: Vec<usize> = all
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.kind == "window")
                    .map(|(i, _)| i)
                    .collect();
                let pairs: Vec<(&str, &str)> = win_indices
                    .iter()
                    .map(|&i| (all[i].app.as_str(), all[i].title.as_str()))
                    .collect();
                crate::protocol::match_app_indices(&pairs, app)
                    .into_iter()
                    .map(|k| all[win_indices[k]].clone())
                    .collect()
            }
            _ => all
                .iter()
                .filter(|s| match selection {
                    Selection::Window(id) => s.id == *id && s.kind == "window",
                    Selection::App(_) => unreachable!(),
                    Selection::Screen(name) => s.kind == "screen" && s.title == *name,
                    Selection::Layout => s.kind == "layout",
                })
                .cloned()
                .collect(),
        };
        if selected.is_empty()
            && let Selection::Screen(name) = selection
        {
            let mut screens: Vec<Source> = all
                .iter()
                .filter(|s| s.kind == "screen")
                .cloned()
                .collect();
            screens.sort_by(|a, b| (a.x, a.y, &a.title).cmp(&(b.x, b.y, &b.title)));
            if name.eq_ignore_ascii_case("primary") {
                if let Some(primary) = screens
                    .iter()
                    .find(|s| s.primary)
                    .cloned()
                    .or_else(|| screens.into_iter().next())
                {
                    selected.push(primary);
                }
            } else if let Ok(index) = name.parse::<usize>()
                && index >= 1
                && let Some(screen) = screens.get(index - 1)
            {
                selected.push(screen.clone());
            }
        }
        if matches!(selection, Selection::App(_)) {
            loop {
                let old = selected.len();
                for source in all {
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

    /// Resolve `(all_sources, effective_sources, status)` atomically in a single display query,
    /// temporarily handing off `--app`/`--window` (or disconnected `--screen`) to the active lock
    /// screen display while locked and snapping right back once unlocked.
    pub fn resolve_selection(
        &self,
        selection: &Selection,
    ) -> Result<(Vec<Source>, Vec<Source>, StreamStatus)> {
        let all = self.sources()?;
        let selected = Self::select_from(&all, selection)?;
        let bounds = self.display_bounds(Some(&all));
        let locker = self.detect_active_screen_locker(&bounds);
        let asleep = self.dpms_is_asleep();
        let empty_status = if selected.is_empty() && locker.is_none() {
            self.inspect_empty_selection_status(selection)
        } else {
            StreamStatus::Active
        };
        let (effective, status) = crate::protocol::resolve_effective_selection(
            selection,
            &all,
            selected,
            locker,
            asleep,
            empty_status,
        );
        Ok((all, effective, status))
    }

    /// Parse `IROH_VIEW_SCALE` environment override if set and valid.
    pub fn env_scale_override() -> Option<f32> {
        std::env::var("IROH_VIEW_SCALE")
            .ok()
            .and_then(|raw| raw.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v.clamp(1.0, 4.0))
    }

    /// Detect the UI scale factor (1.0..=4.0, relative to 96 DPI) for a root-space rectangle.
    ///
    /// Priority: `IROH_VIEW_SCALE` env override -> X11 `RESOURCE_MANAGER` `Xft.dpi` ->
    /// `GDK_SCALE`/`QT_SCALE_FACTOR`/`QT_FONT_DPI` -> XRandR physical monitor DPI for the
    /// monitor containing `(x + w/2, y + h/2)` -> core X11 screen physical DPI -> `1.0`.
    pub fn dpi_scale_for_rect(&self, x: i32, y: i32, w: u32, h: u32) -> f32 {
        if let Some(scale) = Self::env_scale_override() {
            return scale;
        }
        let resources = self.text(self.root(), "RESOURCE_MANAGER");
        if let Some(dpi) = parse_xft_dpi(&resources) {
            return (dpi / 96.0).clamp(1.0, 4.0);
        }
        if let Some(scale) = env_toolkit_scale() {
            return scale.clamp(1.0, 4.0);
        }
        if let Some(scale) = self.randr_physical_scale(x, y, w, h) {
            return scale.clamp(1.0, 4.0);
        }
        unsafe {
            let px = (self.x.XDisplayWidth)(self.raw, self.screen);
            let mm = (self.x.XDisplayWidthMM)(self.raw, self.screen);
            if px > 0 && mm >= 50 {
                let dpi = px as f32 * 25.4 / mm as f32;
                if (60.0..=400.0).contains(&dpi) {
                    return (dpi / 96.0).clamp(1.0, 4.0);
                }
            }
        }
        1.0
    }

    pub fn window_dpi_scale(&self, window: u64) -> f32 {
        match self.geometry(window) {
            Ok((x, y, w, h)) => self.dpi_scale_for_rect(x, y, w, h),
            Err(_) => self.dpi_scale_for_rect(0, 0, 0, 0),
        }
    }

    /// Actively grab the X11 keyboard and confine/grab the pointer to `window` so local
    /// window-manager shortcuts (Alt+Tab, Super, Alt+F4, Super+Drag, etc.) go straight to
    /// the viewer instead of the local desktop.
    pub fn grab_window_input(&self, window: u64) -> Result<()> {
        let mut kb_status = xlib::GrabNotViewable;
        for _ in 0..15 {
            kb_status = unsafe {
                (self.x.XGrabKeyboard)(
                    self.raw,
                    window,
                    0, // owner_events = False: deliver ALL key events directly to `window`
                    xlib::GrabModeAsync,
                    xlib::GrabModeAsync,
                    xlib::CurrentTime,
                )
            };
            if kb_status == xlib::GrabSuccess {
                break;
            }
            if kb_status != xlib::AlreadyGrabbed && kb_status != xlib::GrabNotViewable {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if kb_status != xlib::GrabSuccess {
            bail!("XGrabKeyboard failed (status {kb_status})");
        }

        let pointer_mask = (xlib::ButtonPressMask
            | xlib::ButtonReleaseMask
            | xlib::PointerMotionMask
            | xlib::EnterWindowMask
            | xlib::LeaveWindowMask) as u32;
        let mut ptr_status = xlib::GrabNotViewable;
        for _ in 0..15 {
            ptr_status = unsafe {
                (self.x.XGrabPointer)(
                    self.raw,
                    window,
                    0, // owner_events = False: deliver pointer events (incl. Alt/Super+Click) to `window`
                    pointer_mask,
                    xlib::GrabModeAsync,
                    xlib::GrabModeAsync,
                    window, // confine pointer to the viewer window
                    0,      // None: inherit the window's active cursor
                    xlib::CurrentTime,
                )
            };
            if ptr_status == xlib::GrabSuccess {
                break;
            }
            if ptr_status != xlib::AlreadyGrabbed && ptr_status != xlib::GrabNotViewable {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if ptr_status != xlib::GrabSuccess {
            unsafe {
                (self.x.XUngrabKeyboard)(self.raw, xlib::CurrentTime);
                (self.x.XFlush)(self.raw);
            }
            bail!("XGrabPointer failed (status {ptr_status})");
        }
        unsafe {
            (self.x.XFlush)(self.raw);
        }
        Ok(())
    }

    /// Release active X11 keyboard and pointer grabs held by this display connection.
    pub fn ungrab_window_input(&self) {
        unsafe {
            (self.x.XUngrabKeyboard)(self.raw, xlib::CurrentTime);
            (self.x.XUngrabPointer)(self.raw, xlib::CurrentTime);
            (self.x.XFlush)(self.raw);
        }
    }

    fn randr_physical_scale(&self, x: i32, y: i32, w: u32, h: u32) -> Option<f32> {
        let cx = i64::from(x) + i64::from(w) / 2;
        let cy = i64::from(y) + i64::from(h) / 2;
        unsafe {
            let randr = xrandr::Xrandr::open().ok()?;
            let _xext = lock_xext();
            let mut count = 0;
            let monitors = (randr.XRRGetMonitors)(self.raw, self.root(), 1, &mut count);
            if monitors.is_null() || count <= 0 {
                return None;
            }
            let slice = std::slice::from_raw_parts(monitors, count as usize);
            let chosen = slice
                .iter()
                .find(|m| {
                    cx >= i64::from(m.x)
                        && cy >= i64::from(m.y)
                        && cx < i64::from(m.x) + i64::from(m.width)
                        && cy < i64::from(m.y) + i64::from(m.height)
                })
                .or_else(|| slice.iter().find(|m| m.primary != 0))
                .or_else(|| slice.first());
            let scale = chosen.and_then(|m| {
                if m.mwidth >= 50 && m.mheight >= 50 && m.width > 0 && m.height > 0 {
                    let dpi_x = m.width as f32 * 25.4 / m.mwidth as f32;
                    let dpi_y = m.height as f32 * 25.4 / m.mheight as f32;
                    let dpi = (dpi_x + dpi_y) * 0.5;
                    (60.0..=400.0).contains(&dpi).then_some(dpi / 96.0)
                } else {
                    None
                }
            });
            (randr.XRRFreeMonitors)(monitors);
            scale
        }
    }

    fn inspect_empty_selection_status(&self, selection: &Selection) -> StreamStatus {
        match selection {
            Selection::Window(id) => unsafe {
                let mut attr: xlib::XWindowAttributes = std::mem::zeroed();
                if (self.x.XGetWindowAttributes)(self.raw, *id, &mut attr) != 0
                    && attr.class == xlib::InputOutput
                {
                    let mut title = self.text(*id, "_NET_WM_NAME");
                    if title.is_empty() {
                        title = self.text(*id, "WM_NAME");
                    }
                    StreamStatus::WindowMinimized { id: *id, title }
                } else {
                    StreamStatus::WindowClosed { id: *id }
                }
            },
            Selection::App(app) => {
                if self.has_any_window_for_app(app) {
                    StreamStatus::AppMinimized { app: app.clone() }
                } else {
                    StreamStatus::WaitingForApp { app: app.clone() }
                }
            }
            Selection::Screen(name) => StreamStatus::ScreenUnavailable { name: name.clone() },
            Selection::Layout => StreamStatus::ScreenUnavailable {
                name: "Full screen layout".into(),
            },
        }
    }

    pub fn is_screen_locked(&self) -> bool {
        let bounds = self.display_bounds(None);
        self.detect_active_screen_locker(&bounds).is_some()
    }

    /// Inspect why a selection currently has no visible video (e.g., minimized/hidden/off-screen
    /// window, closed window, app with no open windows, disconnected monitor) or why capture is
    /// covered by a screen locker or DPMS power-saving sleep.
    #[cfg(test)]
    pub fn inspect_selection_status(
        &self,
        selection: &Selection,
        selected: &[Source],
    ) -> StreamStatus {
        let bounds = self.display_bounds(None);
        let locker = self.detect_active_screen_locker(&bounds);
        let asleep = self.dpms_is_asleep();
        if let Some(locker) = locker {
            return if asleep {
                StreamStatus::DisplayAsleep
            } else {
                StreamStatus::ScreenLocked { locker }
            };
        }
        if asleep && !selected.is_empty() {
            return StreamStatus::DisplayAsleep;
        }
        if selected.is_empty() {
            return self.inspect_empty_selection_status(selection);
        }
        StreamStatus::Active
    }

    fn app_window_ids(&self, app: &str) -> Vec<u64> {
        let mut candidates = self.longs(self.root(), "_NET_CLIENT_LIST");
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
                    if !candidates.contains(&w) {
                        candidates.push(w);
                    }
                }
                (self.x.XFree)(children.cast());
            }
        }
        let mut entries: Vec<(u64, String, String)> = Vec::new();
        for window in candidates {
            let is_drawable = unsafe {
                let mut attr: xlib::XWindowAttributes = std::mem::zeroed();
                (self.x.XGetWindowAttributes)(self.raw, window, &mut attr) != 0
                    && attr.class == xlib::InputOutput
            };
            if !is_drawable {
                continue;
            }
            let class = self.text(window, "WM_CLASS");
            let win_app = class.split('\0').next_back().unwrap_or("").to_owned();
            if win_app == "IrohView" {
                continue;
            }
            let mut title = self.text(window, "_NET_WM_NAME");
            if title.is_empty() {
                title = self.text(window, "WM_NAME");
            }
            if crate::protocol::match_screen_locker(&class, &title, None).is_some() {
                continue;
            }
            if !win_app.is_empty() || !title.is_empty() {
                entries.push((window, win_app, title));
            }
        }
        let pairs: Vec<(&str, &str)> = entries
            .iter()
            .map(|(_, a, t)| (a.as_str(), t.as_str()))
            .collect();
        crate::protocol::match_app_indices(&pairs, app)
            .into_iter()
            .map(|i| entries[i].0)
            .collect()
    }

    fn has_any_window_for_app(&self, app: &str) -> bool {
        !self.app_window_ids(app).is_empty()
    }

    fn dpms_fns() -> Option<&'static DpmsFns> {
        static DPMS: std::sync::OnceLock<Option<DpmsFns>> = std::sync::OnceLock::new();
        DPMS.get_or_init(|| unsafe {
            let lib = libc::dlopen(c"libXext.so.6".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if lib.is_null() {
                return None;
            }
            let q = libc::dlsym(lib, c"DPMSQueryExtension".as_ptr());
            let c = libc::dlsym(lib, c"DPMSCapable".as_ptr());
            let i = libc::dlsym(lib, c"DPMSInfo".as_ptr());
            let f = libc::dlsym(lib, c"DPMSForceLevel".as_ptr());
            if q.is_null() || c.is_null() || i.is_null() || f.is_null() {
                return None;
            }
            Some(DpmsFns {
                query: std::mem::transmute::<*mut libc::c_void, DpmsQueryFn>(q),
                capable: std::mem::transmute::<*mut libc::c_void, DpmsCapableFn>(c),
                info: std::mem::transmute::<*mut libc::c_void, DpmsInfoFn>(i),
                force_level: std::mem::transmute::<*mut libc::c_void, DpmsForceLevelFn>(f),
            })
        })
        .as_ref()
    }

    fn dpms_is_asleep(&self) -> bool {
        let Some(fns) = Self::dpms_fns() else {
            return false;
        };
        unsafe {
            let _xext = lock_xext();
            let (mut ev, mut err) = (0, 0);
            if (fns.query)(self.raw, &mut ev, &mut err) == 0 || (fns.capable)(self.raw) == 0 {
                return false;
            }
            let (mut level, mut state) = (0u16, 0u8);
            // DPMSModeOn == 0; Standby == 1, Suspend == 2, Off == 3.
            (fns.info)(self.raw, &mut level, &mut state) != 0 && state != 0 && level != 0
        }
    }

    /// Wake the host X11 display out of DPMS sleep and reset the X11 screensaver timer.
    pub fn wake_display(&self) -> Result<()> {
        unsafe {
            if let Some(fns) = Self::dpms_fns() {
                let _xext = lock_xext();
                let (mut ev, mut err) = (0, 0);
                if (fns.query)(self.raw, &mut ev, &mut err) != 0 && (fns.capable)(self.raw) != 0 {
                    // DPMSModeOn == 0
                    (fns.force_level)(self.raw, 0);
                }
            }
            (self.x.XResetScreenSaver)(self.raw);
            (self.x.XSync)(self.raw, 0);
        }
        Ok(())
    }

    fn send_ewmh_client_message(&self, target: u64, msg_type: &str, data: [i64; 5]) {
        unsafe {
            let mut ev: xlib::XEvent = std::mem::zeroed();
            ev.client_message.type_ = xlib::ClientMessage;
            ev.client_message.display = self.raw;
            ev.client_message.window = target;
            ev.client_message.message_type = self.atom(msg_type);
            ev.client_message.format = 32;
            for (i, &val) in data.iter().enumerate() {
                ev.client_message.data.set_long(i, val);
            }
            (self.x.XSendEvent)(
                self.raw,
                self.root(),
                0,
                xlib::SubstructureRedirectMask | xlib::SubstructureNotifyMask,
                &mut ev,
            );
        }
    }

    /// Unminimize / restore (and optionally maximize) a specific X11 window via EWMH + XMapRaised.
    /// If no EWMH window manager is running (e.g. bare X11/Xvfb), `maximize` falls back to fitting
    /// the window to its monitor / root screen dimensions.
    pub fn restore_window(&self, id: u64, maximize: bool) -> Result<()> {
        unsafe {
            let mut attr: xlib::XWindowAttributes = std::mem::zeroed();
            if (self.x.XGetWindowAttributes)(self.raw, id, &mut attr) == 0 {
                return Ok(());
            }
        }
        // Switch workspace if the window lives on a different virtual desktop (not sticky 0xFFFFFFFF).
        if let Some(&win_desk) = self.longs(id, "_NET_WM_DESKTOP").first()
            && win_desk != 0xFFFF_FFFF
            && let Some(&cur_desk) = self.longs(self.root(), "_NET_CURRENT_DESKTOP").first()
            && win_desk != cur_desk
        {
            self.send_ewmh_client_message(
                self.root(),
                "_NET_CURRENT_DESKTOP",
                [win_desk as i64, xlib::CurrentTime as i64, 0, 0, 0],
            );
        }
        let hidden = self.atom("_NET_WM_STATE_HIDDEN");
        let shaded = self.atom("_NET_WM_STATE_SHADED");
        self.send_ewmh_client_message(id, "_NET_WM_STATE", [0, hidden as i64, shaded as i64, 2, 0]);
        unsafe {
            (self.x.XMapRaised)(self.raw, id);
        }
        // If the window is stranded completely off-screen (e.g. disconnected monitor or parked
        // scratchpad coordinates), bring it back onto the primary monitor / root screen.
        let visible_bounds = self.display_bounds(None);
        let has_ewmh_wm = !self.longs(self.root(), "_NET_SUPPORTING_WM_CHECK").is_empty();
        if let Some((wx, wy, ww, wh)) = self.raw_geometry(id)
            && !crate::protocol::rect_intersects_any(wx, wy, ww, wh, &visible_bounds)
        {
            let target = self
                .monitors()
                .ok()
                .and_then(|mons| {
                    mons.iter()
                        .find(|m| m.primary)
                        .or_else(|| mons.first())
                        .map(|m| (m.x, m.y, m.width, m.height))
                })
                .or_else(|| visible_bounds.first().copied())
                .unwrap_or((0, 0, 1280, 720));
            let (nx, ny, nw, nh) = crate::protocol::place_window_inside_bounds(ww, wh, target);
            // EWMH _NET_MOVERESIZE_WINDOW: gravity=Static(10), x/y/w/h present (0xf << 8), source=2 (pager)
            let flags = 10i64 | (0x0f << 8) | (2 << 12);
            self.send_ewmh_client_message(
                id,
                "_NET_MOVERESIZE_WINDOW",
                [flags, nx as i64, ny as i64, nw as i64, nh as i64],
            );
            if !has_ewmh_wm {
                unsafe {
                    (self.x.XMoveResizeWindow)(self.raw, id, nx, ny, nw, nh);
                }
            }
        }
        self.send_ewmh_client_message(
            id,
            "_NET_ACTIVE_WINDOW",
            [2, xlib::CurrentTime as i64, 0, 0, 0],
        );
        if maximize {
            let max_h = self.atom("_NET_WM_STATE_MAXIMIZED_HORZ");
            let max_v = self.atom("_NET_WM_STATE_MAXIMIZED_VERT");
            self.send_ewmh_client_message(
                id,
                "_NET_WM_STATE",
                [1, max_h as i64, max_v as i64, 2, 0],
            );
            // Bare X11 / Xvfb fallback when no EWMH window manager processes _NET_WM_STATE.
            if !has_ewmh_wm {
                let (mx, my, mw, mh) = self
                    .raw_geometry(id)
                    .and_then(|(wx, wy, ww, wh)| {
                        let cx = i64::from(wx) + i64::from(ww) / 2;
                        let cy = i64::from(wy) + i64::from(wh) / 2;
                        self.monitors().ok().and_then(|monitors| {
                            monitors
                                .iter()
                                .find(|m| {
                                    cx >= i64::from(m.x)
                                        && cy >= i64::from(m.y)
                                        && cx < i64::from(m.x) + i64::from(m.width)
                                        && cy < i64::from(m.y) + i64::from(m.height)
                                })
                                .or_else(|| monitors.iter().find(|m| m.primary))
                                .or_else(|| monitors.first())
                                .map(|m| (m.x, m.y, m.width, m.height))
                        })
                    })
                    .unwrap_or_else(|| unsafe {
                        (
                            0,
                            0,
                            (self.x.XDisplayWidth)(self.raw, self.screen).max(1) as u32,
                            (self.x.XDisplayHeight)(self.raw, self.screen).max(1) as u32,
                        )
                    });
                unsafe {
                    (self.x.XMoveResizeWindow)(self.raw, id, mx, my, mw, mh);
                }
            }
        }
        unsafe {
            (self.x.XSync)(self.raw, 0);
        }
        Ok(())
    }

    /// Unminimize / restore (and optionally maximize) windows belonging to `app`.
    pub fn restore_app(&self, app: &str, maximize: bool) -> Result<usize> {
        let ids = self.app_window_ids(app);
        let mut restored = 0usize;
        for id in ids {
            if self.restore_window(id, maximize).is_ok() {
                restored += 1;
            }
        }
        Ok(restored)
    }

    fn window_locker_match(&self, w: u64) -> Option<String> {
        let class = self.text(w, "WM_CLASS");
        let title = {
            let t = self.text(w, "_NET_WM_NAME");
            if t.is_empty() {
                self.text(w, "WM_NAME")
            } else {
                t
            }
        };
        if let Some(locker) = crate::protocol::match_screen_locker(&class, &title, None) {
            return Some(locker.to_owned());
        }
        if let Some(&pid) = self.longs(w, "_NET_WM_PID").first()
            && pid > 0
            && let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm"))
            && let Some(locker) = crate::protocol::match_screen_locker("", "", Some(&comm))
        {
            return Some(locker.to_owned());
        }
        None
    }

    fn detect_active_screen_locker(&self, display_bounds: &[(i32, i32, u32, u32)]) -> Option<String> {
        let mut children_vec = Vec::new();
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
                children_vec = std::slice::from_raw_parts(children, n as usize).to_vec();
                (self.x.XFree)(children.cast());
            }
        }
        for &w in children_vec.iter().rev() {
            let Ok((wx, wy, ww, wh)) = self.geometry(w) else {
                continue;
            };
            let covers_display = display_bounds.iter().any(|&(bx, by, bw, bh)| {
                let x0 = i64::from(wx).max(i64::from(bx));
                let y0 = i64::from(wy).max(i64::from(by));
                let x1 = (i64::from(wx) + i64::from(ww)).min(i64::from(bx) + i64::from(bw));
                let y1 = (i64::from(wy) + i64::from(wh)).min(i64::from(by) + i64::from(bh));
                if x1 <= x0 || y1 <= y0 {
                    return false;
                }
                let overlap = (x1 - x0) as u64 * (y1 - y0) as u64;
                let area = u64::from(bw) * u64::from(bh);
                area > 0 && overlap * 10 >= area * 8
            });
            if !covers_display {
                continue;
            }
            if let Some(locker) = self.window_locker_match(w) {
                return Some(locker);
            }
            // Also inspect direct children in case a reparenting WM framed the locker window.
            let mut sub_children = Vec::new();
            unsafe {
                let (mut root, mut parent, mut children, mut n) = (0, 0, ptr::null_mut(), 0);
                if (self.x.XQueryTree)(self.raw, w, &mut root, &mut parent, &mut children, &mut n)
                    != 0
                    && !children.is_null()
                {
                    sub_children = std::slice::from_raw_parts(children, n as usize).to_vec();
                    (self.x.XFree)(children.cast());
                }
            }
            for &child in &sub_children {
                if let Some(locker) = self.window_locker_match(child) {
                    return Some(locker);
                }
            }
        }
        if self.is_default_display
            && std::env::var("IROH_VIEW_DISABLE_DBUS_LOCK_CHECK").as_deref() != Ok("1")
        {
            return detect_x11_session_lock_via_dbus(&self.name());
        }
        None
    }

    pub fn is_iroh_view_window(&self, window: u64) -> bool {
        let class = self.text(window, "WM_CLASS");
        class.split('\0').any(|part| part == "IrohView")
    }

    pub fn window_contains_iroh_view(&self, window: u64) -> bool {
        if window == 0 || window == self.root() {
            return false;
        }
        let mut queue = VecDeque::from([(window, 0usize)]);
        let mut visited = 0usize;
        while let Some((w, depth)) = queue.pop_front() {
            if self.is_iroh_view_window(w) {
                return true;
            }
            visited += 1;
            if depth >= 4 || visited >= 64 {
                continue;
            }
            unsafe {
                let (mut root, mut parent, mut children, mut n) = (0, 0, ptr::null_mut(), 0);
                if (self.x.XQueryTree)(self.raw, w, &mut root, &mut parent, &mut children, &mut n)
                    != 0
                    && !children.is_null()
                {
                    for &child in std::slice::from_raw_parts(children, n as usize) {
                        queue.push_back((child, depth + 1));
                    }
                    (self.x.XFree)(children.cast());
                }
            }
        }
        false
    }

    pub fn top_level_frame(&self, window: u64) -> Option<u64> {
        unsafe {
            let mut frame = window;
            for _ in 0..16 {
                let (mut root, mut parent, mut children, mut count) = (0, 0, ptr::null_mut(), 0);
                let found = (self.x.XQueryTree)(
                    self.raw,
                    frame,
                    &mut root,
                    &mut parent,
                    &mut children,
                    &mut count,
                );
                if !children.is_null() {
                    (self.x.XFree)(children.cast());
                }
                if found == 0 {
                    return None;
                }
                if parent == root || parent == 0 {
                    return Some(frame);
                }
                frame = parent;
            }
            Some(frame)
        }
    }

    pub fn topmost_root_child_at(&self, root_x: i32, root_y: i32) -> Option<u64> {
        unsafe {
            let (mut dx, mut dy, mut child) = (0, 0, 0u64);
            let ok = (self.x.XTranslateCoordinates)(
                self.raw,
                self.root(),
                self.root(),
                root_x,
                root_y,
                &mut dx,
                &mut dy,
                &mut child,
            );
            if ok != 0 && child != 0 {
                Some(child)
            } else {
                None
            }
        }
    }

    pub fn is_occluded_by_viewer(&self, root_x: i32, root_y: i32) -> bool {
        let Some(top) = self.topmost_root_child_at(root_x, root_y) else {
            return false;
        };
        self.window_contains_iroh_view(top)
    }

    pub fn overlaps_any_viewer(&self, x: i32, y: i32, width: u32, height: u32) -> bool {
        let x2 = i64::from(x) + i64::from(width);
        let y2 = i64::from(y) + i64::from(height);
        unsafe {
            let (mut root, mut parent, mut children, mut n) = (0, 0, ptr::null_mut(), 0);
            if (self.x.XQueryTree)(
                self.raw,
                self.root(),
                &mut root,
                &mut parent,
                &mut children,
                &mut n,
            ) == 0
                || children.is_null()
            {
                return false;
            }
            let list = std::slice::from_raw_parts(children, n as usize).to_vec();
            (self.x.XFree)(children.cast());
            for w in list {
                let mut attr: xlib::XWindowAttributes = std::mem::zeroed();
                if (self.x.XGetWindowAttributes)(self.raw, w, &mut attr) == 0
                    || attr.map_state != xlib::IsViewable
                {
                    continue;
                }
                let wx1 = i64::from(attr.x);
                let wy1 = i64::from(attr.y);
                let wx2 = wx1 + i64::from(attr.width) + 2 * i64::from(attr.border_width);
                let wy2 = wy1 + i64::from(attr.height) + 2 * i64::from(attr.border_width);
                if wx1 < x2 && wx2 > i64::from(x) && wy1 < y2 && wy2 > i64::from(y)
                    && self.window_contains_iroh_view(w)
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn client_window_at(&self, root_x: i32, root_y: i32) -> Option<u64> {
        let top = self.topmost_root_child_at(root_x, root_y)?;
        if self.window_contains_iroh_view(top) {
            return None;
        }
        if let Ok(win) = self.resolve_client_window(top) {
            return Some(win);
        }
        Some(top)
    }

    pub fn resolve_client_window(&self, subwindow: u64) -> Result<u64> {
        ensure!(
            subwindow != 0 && subwindow != self.root(),
            "no window selected (clicked desktop background)"
        );
        ensure!(
            !self.window_contains_iroh_view(subwindow),
            "cannot pick an IrohView viewer window"
        );
        let sources = self.sources()?;
        let selectable: HashSet<u64> = sources
            .iter()
            .filter(|s| s.kind == "window")
            .map(|s| s.id)
            .collect();
        if selectable.contains(&subwindow) {
            return Ok(subwindow);
        }
        // Walk descendants (breadth-first) to unwrap reparenting WM frames.
        let mut queue = VecDeque::from([(subwindow, 0usize)]);
        let mut wm_state_fallback = None;
        let mut visited = 0usize;
        while let Some((w, depth)) = queue.pop_front() {
            if selectable.contains(&w) {
                return Ok(w);
            }
            if wm_state_fallback.is_none()
                && w != subwindow
                && !self.property(w, "WM_STATE").1.is_empty()
                && self.geometry(w).is_ok()
            {
                wm_state_fallback = Some(w);
            }
            visited += 1;
            if depth >= 6 || visited >= 128 {
                continue;
            }
            unsafe {
                let (mut root, mut parent, mut children, mut n) = (0, 0, ptr::null_mut(), 0);
                if (self.x.XQueryTree)(self.raw, w, &mut root, &mut parent, &mut children, &mut n)
                    != 0
                    && !children.is_null()
                {
                    for &child in std::slice::from_raw_parts(children, n as usize) {
                        queue.push_back((child, depth + 1));
                    }
                    (self.x.XFree)(children.cast());
                }
            }
        }
        if let Some(w) = wm_state_fallback {
            return Ok(w);
        }
        if self.geometry(subwindow).is_ok() {
            return Ok(subwindow);
        }
        bail!("selected window is no longer available")
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // Upstream libXext (`xge_close_display`) and libXi (`XInputClose`) free their global
        // `XExtensionInfo` structs when `ndisplays` hits 0 inside `XCloseDisplay` without locking
        // against concurrent `XextAddDisplay`/`XextFindDisplay` calls on other threads.
        let _xext = lock_xext();
        unsafe {
            (self.x.XCloseDisplay)(self.raw);
        }
    }
}

/// Normalize an X11 DISPLAY string (e.g. `:0.0` -> `:0`) for comparing against systemd-logind.
fn normalize_x11_display(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some((base, screen)) = trimmed.rsplit_once('.')
        && !base.is_empty()
        && screen.chars().all(|c| c.is_ascii_digit())
    {
        return base;
    }
    trimmed
}

/// Fallback lock-screen check for real desktop X11 sessions (KDE X11, GNOME X11, Xfce, Mate,
/// Cinnamon, logind-managed lockers) when the locker doesn't expose a recognizable WM_CLASS/title.
/// Scoped to matching logind X11 sessions so isolated Xvfb displays are never polluted.
fn detect_x11_session_lock_via_dbus(display_name: &str) -> Option<String> {
    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::OwnedObjectPath;

    let want_disp = normalize_x11_display(display_name);
    let mut matched_session = false;
    if let Ok(sys) = Connection::system()
        && let Ok(mgr) = Proxy::new(
            &sys,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
    {
        type Session = (String, u32, String, String, OwnedObjectPath);
        let uid = unsafe { libc::geteuid() };
        if let Ok(sessions) = mgr.call::<_, _, Vec<Session>>("ListSessions", &()) {
            let mut saw_any_user_session = false;
            for (_, owner, _, _, path) in sessions {
                if owner != uid {
                    continue;
                }
                saw_any_user_session = true;
                let Ok(sess) = Proxy::new(
                    &sys,
                    "org.freedesktop.login1",
                    path,
                    "org.freedesktop.login1.Session",
                ) else {
                    continue;
                };
                if sess.get_property::<String>("Type").as_deref() != Ok("x11") {
                    continue;
                }
                let sess_disp = sess.get_property::<String>("Display").unwrap_or_default();
                if sess_disp.is_empty() || normalize_x11_display(&sess_disp) != want_disp {
                    continue;
                }
                matched_session = true;
                if sess.get_property::<bool>("LockedHint").unwrap_or(false) {
                    return Some("X11 lock screen".into());
                }
            }
            if saw_any_user_session && !matched_session {
                // Running on a secondary/isolated X11 display (e.g. Xvfb `:99`) unrelated to the
                // user's login session: never let the main desktop's D-Bus screensaver pollute it.
                return None;
            }
        }
    }
    if matched_session && let Ok(conn) = Connection::session() {
        if let Ok(proxy) = Proxy::new(
            &conn,
            "org.freedesktop.ScreenSaver",
            "/ScreenSaver",
            "org.freedesktop.ScreenSaver",
        ) && proxy.call::<_, _, bool>("GetActive", &()).unwrap_or(false)
        {
            return Some("ScreenSaver".into());
        }
        if let Ok(proxy) = Proxy::new(
            &conn,
            "org.gnome.ScreenSaver",
            "/org/gnome/ScreenSaver",
            "org.gnome.ScreenSaver",
        ) && proxy.call::<_, _, bool>("GetActive", &()).unwrap_or(false)
        {
            return Some("gnome-screensaver".into());
        }
    }
    None
}

pub use crate::capture_types::{CapturedFrame, DamagePoll};

/// Brief settle delay after a top-level X11 `MapNotify`/`UnmapNotify` (e.g. tiling WM workspace
/// switches) so newly mapped windows finish handling `Expose` before `CopyArea(root)` snaps their
/// transient `background_pixel`. Zero latency is added to normal draws without map/unmap events.
const MAP_SETTLE_DELAY: Duration = Duration::from_millis(16);
/// Hard upper bound on how long consecutive map/unmap bursts can defer a pending capture.
const MAP_SETTLE_MAX_DEFER: Duration = Duration::from_millis(32);

/// Pure, clock-injected settle gate for X11 root `MapNotify`/`UnmapNotify` transitions.
#[derive(Debug, Clone, Default)]
pub(crate) struct MapSettleGate {
    pending_dirty: bool,
    defer_started: Option<Instant>,
    settle_until: Option<Instant>,
}

impl MapSettleGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe damage (already clipped to this capture region) and top-level map/unmap events.
    ///
    /// - `map_or_unmap` alone never marks the region dirty (so mapping a window on another
    ///   monitor cannot wake an idle monitor capture).
    /// - When `damaged` is true with no active settle window, returns `dirty = true` immediately
    ///   (0 ms added latency).
    /// - When `map_or_unmap` arrives, arms a bounded settle window (`MAP_SETTLE_DELAY`, capped at
    ///   `MAP_SETTLE_MAX_DEFER` from the start of the burst) and retains `pending_dirty` until
    ///   `now >= settle_until`.
    pub fn poll(&mut self, damaged: bool, map_or_unmap: bool, now: Instant) -> DamagePoll {
        if damaged {
            self.pending_dirty = true;
        }
        if map_or_unmap {
            let started = *self.defer_started.get_or_insert(now);
            let max_deadline = started + MAP_SETTLE_MAX_DEFER;
            let target = (now + MAP_SETTLE_DELAY).min(max_deadline);
            self.settle_until = Some(match self.settle_until {
                Some(prev) => prev.max(target).min(max_deadline),
                None => target,
            });
        }
        if let Some(until) = self.settle_until {
            if now < until {
                return DamagePoll {
                    dirty: false,
                    settling: true,
                };
            }
            self.defer_started = None;
            self.settle_until = None;
        }
        let dirty = self.pending_dirty;
        self.pending_dirty = false;
        DamagePoll {
            dirty,
            settling: false,
        }
    }
}

/// Event-driven X11 `XDamage` tracker for skipping capture/encode of static frames.
pub struct X11DamageTracker {
    conn: x11rb::rust_connection::RustConnection,
    damage: u32,
    /// Optional root-space clip rectangle `(x, y, w, h)` for monitor/layout capture so damage
    /// on an unrelated monitor does not wake capture.
    region: Option<(i32, i32, u32, u32)>,
    settle: MapSettleGate,
}

impl X11DamageTracker {
    pub fn open(
        display_name: Option<&str>,
        drawable: Option<u32>,
        region: Option<(i32, i32, u32, u32)>,
    ) -> Result<Self> {
        use anyhow::Context as _;
        use x11rb::{
            connection::Connection,
            protocol::{
                damage::{self, ConnectionExt as _, ReportLevel},
                xproto::{ChangeWindowAttributesAux, ConnectionExt as _, EventMask},
            },
        };
        let (conn, screen_num) = x11rb::rust_connection::RustConnection::connect(display_name)
            .context("connect X11 for XDamage")?;
        damage::query_version(&conn, 1, 1)?
            .reply()
            .context("XDamage extension unavailable")?;
        let target = drawable.unwrap_or_else(|| conn.setup().roots[screen_num].root);
        if drawable.is_none() {
            // Subscribe to root MapNotify/UnmapNotify so workspace switches settle briefly
            // before CopyArea(root) snapshots newly mapped windows mid-Expose.
            let _ = conn.change_window_attributes(
                target,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
            );
        }
        let damage = conn.generate_id()?;
        let level = if region.is_some() {
            ReportLevel::BOUNDING_BOX
        } else {
            ReportLevel::NON_EMPTY
        };
        conn.damage_create(damage, target, level)?.check()?;
        conn.flush()?;
        Ok(Self {
            conn,
            damage,
            region,
            settle: MapSettleGate::new(),
        })
    }

    /// Drain queued `DamageNotify` + `MapNotify`/`UnmapNotify` events, subtract/re-arm the damage
    /// object, and return whether the tracked region is ready to capture or settling after a map.
    pub fn poll_damage(&mut self) -> DamagePoll {
        use x11rb::{
            connection::Connection,
            protocol::{Event, damage::ConnectionExt as _},
        };
        let mut saw_event = false;
        let mut dirty = false;
        let mut map_or_unmap = false;
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(Event::DamageNotify(ev))) if ev.damage == self.damage => {
                    saw_event = true;
                    if let Some((rx, ry, rw, rh)) = self.region {
                        let ax0 = i64::from(ev.area.x);
                        let ay0 = i64::from(ev.area.y);
                        let aw = i64::from(ev.area.width);
                        let ah = i64::from(ev.area.height);
                        if aw == 0 || ah == 0 {
                            dirty = true;
                        } else {
                            let ax1 = ax0 + aw;
                            let ay1 = ay0 + ah;
                            let rx0 = i64::from(rx);
                            let ry0 = i64::from(ry);
                            let rx1 = rx0 + i64::from(rw);
                            let ry1 = ry0 + i64::from(rh);
                            if ax0 < rx1 && ax1 > rx0 && ay0 < ry1 && ay1 > ry0 {
                                dirty = true;
                            }
                        }
                    } else {
                        dirty = true;
                    }
                }
                Ok(Some(Event::MapNotify(_) | Event::UnmapNotify(_))) => {
                    map_or_unmap = true;
                }
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => {
                    return DamagePoll {
                        dirty: true,
                        settling: false,
                    };
                }
            }
        }
        if saw_event {
            let _ = self.conn.damage_subtract(self.damage, 0u32, 0u32);
            let _ = self.conn.flush();
        }
        self.settle.poll(dirty, map_or_unmap, Instant::now())
    }
}

impl Drop for X11DamageTracker {
    fn drop(&mut self) {
        use x11rb::{connection::Connection, protocol::damage::ConnectionExt as _};
        let _ = self.conn.damage_destroy(self.damage);
        let _ = self.conn.flush();
    }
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
    damage: Option<X11DamageTracker>,
    ui_scale: u32,
}

impl Capture {
    pub fn new(
        source: &Source,
        gpu_mode: Option<crate::capture_gpu::CaptureMode>,
        mirror_guard: bool,
    ) -> Result<Self> {
        Self::new_on_display(None, source, gpu_mode, mirror_guard)
    }

    pub(crate) fn new_on_display(
        display_name: Option<&str>,
        source: &Source,
        gpu_mode: Option<crate::capture_gpu::CaptureMode>,
        mirror_guard: bool,
    ) -> Result<Self> {
        ensure!(
            source.width >= 2
                && source.height >= 2
                && u64::from(source.width) * u64::from(source.height) <= 33_177_600,
            "unsupported capture dimensions"
        );
        let display = Display::open_named(display_name)?;
        let shm = xshm::Xext::open()?;
        let composite = source.kind == "window";
        unsafe {
            let mut attr: xlib::XWindowAttributes = std::mem::zeroed();
            let window = if composite {
                source.id
            } else {
                display.root()
            };
            ensure!(
                (display.x.XGetWindowAttributes)(display.raw, window, &mut attr) != 0,
                "window disappeared"
            );
            ensure!(
                attr.map_state == xlib::IsViewable,
                "window is not mapped"
            );
            ensure!(
                attr.class == xlib::InputOutput && attr.depth > 0 && !attr.visual.is_null(),
                "window is not drawable"
            );
            ensure!(
                (*attr.visual).red_mask == 0xff0000
                    && (*attr.visual).green_mask == 0xff00
                    && (*attr.visual).blue_mask == 0xff,
                "capture requires an 8-bit TrueColor visual"
            );
            struct CompositeCleanup<'a> {
                display: &'a Display,
                window: u64,
                redirected: bool,
                pixmap: u64,
            }
            impl Drop for CompositeCleanup<'_> {
                fn drop(&mut self) {
                    let _xext = lock_xext();
                    unsafe {
                        if self.pixmap != 0 {
                            (self.display.x.XFreePixmap)(self.display.raw, self.pixmap);
                        }
                        if self.redirected {
                            composite::XCompositeUnredirectWindow(
                                self.display.raw,
                                self.window,
                                0,
                            );
                        }
                    }
                }
            }
            let mut comp_guard = CompositeCleanup {
                display: &display,
                window: source.id,
                redirected: false,
                pixmap: 0,
            };
            if composite {
                let _xext = lock_xext();
                let (mut event, mut error) = (0, 0);
                ensure!(
                    composite::XCompositeQueryExtension(display.raw, &mut event, &mut error) != 0,
                    "XComposite unavailable"
                );
                composite::XCompositeRedirectWindow(display.raw, source.id, 0);
                comp_guard.redirected = true;
                (display.x.XSync)(display.raw, 0);
                let pix = composite::XCompositeNameWindowPixmap(display.raw, source.id);
                ensure!(pix != 0, "XCompositeNameWindowPixmap returned None");
                comp_guard.pixmap = pix;
                // Verify the named pixmap actually exists on the X server (catches windows that
                // unmapped in the race window between XGetWindowAttributes and NameWindowPixmap).
                let (mut r, mut px, mut py, mut pw, mut ph, mut bw, mut depth) =
                    (0, 0, 0, 0, 0, 0, 0);
                ensure!(
                    (display.x.XGetGeometry)(
                        display.raw,
                        pix,
                        &mut r,
                        &mut px,
                        &mut py,
                        &mut pw,
                        &mut ph,
                        &mut bw,
                        &mut depth,
                    ) != 0
                        && pw >= source.width
                        && ph >= source.height,
                    "XComposite window pixmap unavailable (window unmapped or resized)"
                );
            }
            let pixmap = comp_guard.pixmap;
            let mut info: Box<xshm::XShmSegmentInfo> = Box::new(std::mem::zeroed());
            let image = {
                let _xext = lock_xext();
                (shm.XShmCreateImage)(
                    display.raw,
                    attr.visual,
                    attr.depth as u32,
                    xlib::ZPixmap,
                    ptr::null_mut(),
                    &mut *info,
                    source.width,
                    source.height,
                )
            };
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
            {
                let _xext = lock_xext();
                (shm.XShmAttach)(display.raw, &mut *info);
                (display.x.XSync)(display.raw, 0);
            }
            libc::shmctl(info.shmid, libc::IPC_RMID, ptr::null_mut());
            let dpi_scale =
                display.dpi_scale_for_rect(source.x, source.y, source.width, source.height);
            let res_floor = (source.width as f32 / 1920.0)
                .min(source.height as f32 / 1080.0)
                .clamp(1.0, 2.0);
            let ui_scale = crate::overlay::quantize_scale(dpi_scale.max(res_floor));
            let gpu = if let Some(gpu_mode) = gpu_mode
                && std::env::var("IROH_VIEW_GPU_CAPTURE").as_deref() != Ok("0")
            {
                let (drawable, x, y) = if composite {
                    (pixmap, 0, 0)
                } else {
                    (display.root(), source.x, source.y)
                };
                let res = match gpu_mode {
                    crate::capture_gpu::CaptureMode::Dri3 => crate::capture_gpu::Capture::new(
                        drawable,
                        x,
                        y,
                        source.width,
                        source.height,
                        attr.depth,
                        ui_scale,
                    ),
                    crate::capture_gpu::CaptureMode::X11Pixmap => {
                        crate::capture_gpu::Capture::new_x11_pixmap(
                            drawable,
                            x,
                            y,
                            source.width,
                            source.height,
                            attr.depth,
                            ui_scale,
                        )
                    }
                };
                match res {
                    Ok(capture) => Some(capture),
                    Err(e) => {
                        let label = match gpu_mode {
                            crate::capture_gpu::CaptureMode::X11Pixmap => "GLX-TFP",
                            crate::capture_gpu::CaptureMode::Dri3 => "DRI3",
                        };
                        eprintln!("{label} capture unavailable; using MIT-SHM: {e:#}");
                        None
                    }
                }
            } else {
                None
            };
            let mirror_guard = if mirror_guard && pixmap == 0 {
                crate::mirror_guard::Rect::new(source.x, source.y, source.width, source.height)
                    .and_then(|rect| {
                        match crate::mirror_guard::X11MirrorGuard::open_with_scale(rect, ui_scale) {
                            Ok(guard) => Some(guard),
                            Err(e) => {
                                eprintln!("Hall-of-mirrors guard unavailable: {e:#}");
                                None
                            }
                        }
                    })
            } else {
                None
            };
            let damage = if std::env::var("IROH_VIEW_IDLE_SKIP").as_deref() != Ok("0") {
                let (drawable, region) = if composite {
                    (Some(source.id as u32), None)
                } else {
                    (None, Some((source.x, source.y, source.width, source.height)))
                };
                X11DamageTracker::open(display_name, drawable, region).ok()
            } else {
                None
            };
            // Disarm error-path cleanup now that `Capture` takes ownership of `pixmap` & redirect.
            comp_guard.pixmap = 0;
            comp_guard.redirected = false;
            drop(comp_guard);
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
                damage,
                ui_scale,
            })
        }
    }
    pub fn take_damage(&mut self) -> Option<DamagePoll> {
        self.damage.as_mut().map(X11DamageTracker::poll_damage)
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
                    let label = match gpu.mode() {
                        crate::capture_gpu::CaptureMode::X11Pixmap => "GLX-TFP",
                        crate::capture_gpu::CaptureMode::Dri3 => "DRI3",
                    };
                    eprintln!("{label} capture failed; using MIT-SHM: {e:#}");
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
            let shm_ok = {
                let _xext = lock_xext();
                (self.shm.XShmGetImage)(self.display.raw, drawable, self.image, x, y, !0) != 0
            };
            ensure!(shm_ok, "capture source unavailable");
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
            crate::mirror_guard::apply_bgra_masks(dst, stride, w, h, masks, self.ui_scale);
            let mut out = ffmpeg_next::frame::Video::empty();
            ensure!(
                ffmpeg_next::ffi::av_frame_ref(out.as_mut_ptr(), buf.as_ptr()) >= 0,
                "failed to reference capture frame"
            );
            Ok(CapturedFrame::Cpu(out))
        }
    }
    pub fn disable_gpu(&mut self, error: &anyhow::Error) {
        let label = match self.gpu.as_ref().map(crate::capture_gpu::Capture::mode) {
            Some(crate::capture_gpu::CaptureMode::X11Pixmap) => "GLX-TFP",
            _ => "DRI3",
        };
        eprintln!("{label} capture failed; using MIT-SHM: {error:#}");
        self.gpu = None;
    }
    pub fn name(&self) -> &'static str {
        match self.gpu.as_ref().map(crate::capture_gpu::Capture::mode) {
            Some(crate::capture_gpu::CaptureMode::X11Pixmap) => {
                "XComposite/GLX-TFP (GPU snapshot)"
            }
            Some(crate::capture_gpu::CaptureMode::Dri3) => "XComposite/DRI3 (GPU snapshot)",
            None => "XComposite/MIT-SHM (CPU copy)",
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _xext = lock_xext();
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

const MPX_MASTER_BASE: &str = "iroh-view";

fn is_reusable_mpx_master_name(name: &str) -> bool {
    name == "iroh-view pointer"
        || (name.starts_with("iroh-view-") && name.ends_with(" pointer"))
}

struct MpxDevice {
    xi2: xinput2::XInput2,
    xi1: xinput::XInput,
    master_pointer_id: i32,
    master_keyboard_id: i32,
    slave_pointer: *mut xinput::XDevice,
    slave_keyboard: *mut xinput::XDevice,
}

impl MpxDevice {
    fn find_existing(display: &Display, xi2: &xinput2::XInput2) -> Option<(i32, i32, i32, i32)> {
        unsafe {
            let mut count = 0;
            let devs = (xi2.XIQueryDevice)(display.raw, xinput2::XIAllDevices, &mut count);
            if devs.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts(devs, count.max(0) as usize);

            // Prefer the canonical `"iroh-view pointer"` master, falling back to any
            // legacy `"iroh-view-* pointer"` master that still has attached XTEST slaves.
            let mut candidates: Vec<(bool, i32, i32)> = Vec::new();
            for dev in slice {
                if dev._use == xinput2::XIMasterPointer
                    && dev.enabled != 0
                    && !dev.name.is_null()
                {
                    let name = CStr::from_ptr(dev.name).to_string_lossy();
                    if is_reusable_mpx_master_name(&name) {
                        let preferred = name == "iroh-view pointer";
                        candidates.push((preferred, dev.deviceid, dev.attachment));
                    }
                }
            }
            candidates.sort_by_key(|(preferred, _, _)| !*preferred);

            let mut found = None;
            for (_, mp, mk) in candidates {
                let mut sp = None;
                let mut sk = None;
                for dev in slice {
                    let name = if dev.name.is_null() {
                        std::borrow::Cow::Borrowed("")
                    } else {
                        CStr::from_ptr(dev.name).to_string_lossy()
                    };
                    if dev._use == xinput2::XISlavePointer
                        && dev.attachment == mp
                        && (name.contains("XTEST") || sp.is_none())
                    {
                        sp = Some(dev.deviceid);
                    } else if dev._use == xinput2::XISlaveKeyboard
                        && dev.attachment == mk
                        && (name.contains("XTEST") || sk.is_none())
                    {
                        sk = Some(dev.deviceid);
                    }
                }
                if let (Some(sp), Some(sk)) = (sp, sk) {
                    found = Some((mp, mk, sp, sk));
                    break;
                }
            }
            (xi2.XIFreeDeviceInfo)(devs);
            found
        }
    }

    /// Acquire or lazily create a single session-persistent MPX master pair (`iroh-view`).
    ///
    /// We intentionally reuse one persistent master pair and NEVER call
    /// `XIChangeHierarchy(XIRemoveMaster)`. Removing an MPX master deletes both the master
    /// pointer and its child XTEST slave in the same `XI_HierarchyChanged` event, which
    /// triggers a double-free in Qt 6's `QXcbConnection::xi2SetupDevices()` (QTBUG-146876)
    /// and segfaults every running Qt 6 XCB application on the desktop (e.g. Konsole, kmux).
    fn acquire(display: &Display) -> Result<Self> {
        let _guard = lock_xext();
        let xi2 = xinput2::XInput2::open()?;
        let xi1 = xinput::XInput::open()?;
        unsafe {
            let (mut major, mut minor) = (2, 0);
            let status = (xi2.XIQueryVersion)(display.raw, &mut major, &mut minor);
            ensure!(
                status == xlib::Success as i32 && major >= 2,
                "XInput2 >= 2.0 unavailable"
            );

            let ids = if let Some(existing) = Self::find_existing(display, &xi2) {
                existing
            } else {
                let name_c = CString::new(MPX_MASTER_BASE)?;
                let mut change = xinput2::XIAnyHierarchyChangeInfo::default();
                let add = &mut *change.add();
                add._type = xinput2::XIAddMaster;
                add.name = name_c.as_ptr().cast_mut();
                add.send_core = 1;
                add.enable = 1;
                let status = (xi2.XIChangeHierarchy)(display.raw, &mut change, 1);
                (display.x.XSync)(display.raw, 0);
                ensure!(
                    status == 0,
                    "XIChangeHierarchy(XIAddMaster) failed with status {status}"
                );
                Self::find_existing(display, &xi2).ok_or_else(|| {
                    anyhow::anyhow!(
                        "failed to discover XTEST slave devices for new MPX master {MPX_MASTER_BASE}"
                    )
                })?
            };

            let (mp, mk, sp, sk) = ids;
            let slave_pointer = (xi1.XOpenDevice)(display.raw, sp as libc::c_ulong);
            let slave_keyboard = (xi1.XOpenDevice)(display.raw, sk as libc::c_ulong);
            if slave_pointer.is_null() || slave_keyboard.is_null() {
                if !slave_pointer.is_null() {
                    (xi1.XCloseDevice)(display.raw, slave_pointer);
                }
                if !slave_keyboard.is_null() {
                    (xi1.XCloseDevice)(display.raw, slave_keyboard);
                }
                bail!("XOpenDevice failed for MPX XTEST slaves ({sp}, {sk})");
            }

            Ok(Self {
                xi2,
                xi1,
                master_pointer_id: mp,
                master_keyboard_id: mk,
                slave_pointer,
                slave_keyboard,
            })
        }
    }

    /// Release client-side XDevice handles, clear MPX keyboard focus, and park the idle
    /// pointer at the bottom-right corner without calling `XIRemoveMaster` (QTBUG-146876).
    fn release(&mut self, display: &Display, test: &xtest::Xf86vmode) {
        let _xext = lock_xext();
        unsafe {
            if self.master_keyboard_id > 0 {
                let _ = (self.xi2.XISetFocus)(
                    display.raw,
                    self.master_keyboard_id,
                    0,
                    xlib::CurrentTime,
                );
            }
            if !self.slave_pointer.is_null() {
                let w = (display.x.XDisplayWidth)(display.raw, display.screen).max(1) - 1;
                let h = (display.x.XDisplayHeight)(display.raw, display.screen).max(1) - 1;
                let mut axes = [w, h];
                (test.XTestFakeDeviceMotionEvent)(
                    display.raw,
                    self.slave_pointer,
                    0,
                    0,
                    axes.as_mut_ptr(),
                    2,
                    0,
                );
                (self.xi1.XCloseDevice)(display.raw, self.slave_pointer);
                self.slave_pointer = ptr::null_mut();
            }
            if !self.slave_keyboard.is_null() {
                (self.xi1.XCloseDevice)(display.raw, self.slave_keyboard);
                self.slave_keyboard = ptr::null_mut();
            }
            (display.x.XSync)(display.raw, 0);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputBackendMode {
    Auto,
    ForceUinput,
    ForceXTest,
}

impl InputBackendMode {
    fn from_env() -> Self {
        match std::env::var("IROH_VIEW_INPUT")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "uinput" | "kernel" => Self::ForceUinput,
            "xtest" | "x11" => Self::ForceXTest,
            _ => Self::Auto,
        }
    }
}

pub struct InputSink {
    display: Display,
    test: xtest::Xf86vmode,
    mpx: Option<MpxDevice>,
    uinput: Option<crate::uinput::UinputSink>,
    uinput_attempted: bool,
    uinput_mode: InputBackendMode,
    always_uinput: bool,
    using_uinput: bool,
    screen_locked: bool,
    display_asleep: bool,
    last_dpms_wake: Option<Instant>,
    isolated: bool,
    last_pointer_pos: Option<(i32, i32)>,
    last_motion_occluded: bool,
    keys: HashSet<u32>,
    buttons: HashSet<u32>,
}

impl InputSink {
    fn raise_window(&self, window: u64) -> bool {
        let Some(frame) = self.display.top_level_frame(window) else {
            return false;
        };
        let d = &self.display;
        unsafe {
            // Raise the WM frame as well as the client before XTest targets the root coordinates.
            (d.x.XRaiseWindow)(d.raw, frame);
            (d.x.XRaiseWindow)(d.raw, window);
            (d.x.XSync)(d.raw, 0);
        }
        true
    }

    #[allow(dead_code)]
    pub fn new(isolated: bool) -> Result<Self> {
        Self::new_with_options(isolated, false)
    }

    pub fn new_with_options(isolated: bool, prefer_uinput: bool) -> Result<Self> {
        Self::new_on_display(None, isolated, prefer_uinput)
    }

    pub(crate) fn new_on_display(
        display_name: Option<&str>,
        isolated: bool,
        prefer_uinput: bool,
    ) -> Result<Self> {
        let display = Display::open_named(display_name)?;
        let test = xtest::Xf86vmode::open()?;
        {
            let _xext = lock_xext();
            unsafe {
                // Remain impervious to XGrabServer calls from screen lockers or window managers.
                (test.XTestGrabControl)(display.raw, 1);
                (display.x.XFlush)(display.raw);
            }
        }
        let mpx = if isolated {
            match MpxDevice::acquire(&display) {
                Ok(dev) => {
                    eprintln!(
                        "Local isolated MPX input active (reusable master pointer {}, master keyboard {})",
                        dev.master_pointer_id, dev.master_keyboard_id
                    );
                    Some(dev)
                }
                Err(e) => {
                    eprintln!("XInput2 MPX unavailable ({e:#}); falling back to core XTest input");
                    None
                }
            }
        } else {
            None
        };
        let uinput_mode = if display_name.is_some() {
            InputBackendMode::ForceXTest
        } else {
            InputBackendMode::from_env()
        };
        let always_uinput = !isolated
            && (uinput_mode == InputBackendMode::ForceUinput
                || (uinput_mode == InputBackendMode::Auto && prefer_uinput));
        let mut uinput = None;
        let mut uinput_attempted = false;
        if always_uinput {
            uinput_attempted = true;
            match crate::uinput::UinputSink::open() {
                Ok(dev) => {
                    eprintln!("Kernel /dev/uinput input backend active");
                    uinput = Some(dev);
                }
                Err(e) => {
                    eprintln!("Kernel /dev/uinput unavailable ({e:#}); using XTest input");
                }
            }
        }
        let using_uinput = always_uinput && uinput.is_some();
        Ok(Self {
            display,
            test,
            mpx,
            uinput,
            uinput_attempted,
            uinput_mode,
            always_uinput,
            using_uinput,
            screen_locked: false,
            display_asleep: false,
            last_dpms_wake: None,
            isolated,
            last_pointer_pos: None,
            last_motion_occluded: false,
            keys: HashSet::new(),
            buttons: HashSet::new(),
        })
    }

    fn should_use_uinput(&self) -> bool {
        !self.isolated
            && self.uinput.is_some()
            && (self.always_uinput || self.screen_locked || self.display_asleep)
    }

    fn release_xtest_all(&mut self) {
        let d = &self.display;
        let _xext = lock_xext();
        unsafe {
            for code in self.keys.drain() {
                if let Some(mpx) = &self.mpx {
                    (self.test.XTestFakeDeviceKeyEvent)(
                        d.raw,
                        mpx.slave_keyboard,
                        code,
                        0,
                        ptr::null_mut(),
                        0,
                        0,
                    );
                } else {
                    (self.test.XTestFakeKeyEvent)(d.raw, code, 0, 0);
                }
            }
            for b in self.buttons.drain() {
                if let Some(mpx) = &self.mpx {
                    (self.test.XTestFakeDeviceButtonEvent)(
                        d.raw,
                        mpx.slave_pointer,
                        b,
                        0,
                        ptr::null_mut(),
                        0,
                        0,
                    );
                } else {
                    (self.test.XTestFakeButtonEvent)(d.raw, b, 0, 0);
                }
            }
            (d.x.XFlush)(d.raw);
        }
    }

    pub fn set_stream_status(&mut self, status: &StreamStatus) {
        self.screen_locked = matches!(status, StreamStatus::ScreenLocked { .. });
        self.display_asleep = matches!(status, StreamStatus::DisplayAsleep);
        if !self.isolated
            && self.screen_locked
            && self.uinput_mode != InputBackendMode::ForceXTest
            && self.uinput.is_none()
            && !self.uinput_attempted
        {
            self.uinput_attempted = true;
            match crate::uinput::UinputSink::open() {
                Ok(dev) => {
                    eprintln!("Lock screen active: enabled /dev/uinput kernel input backend");
                    self.uinput = Some(dev);
                }
                Err(e) => {
                    eprintln!(
                        "Lock screen active: /dev/uinput unavailable ({e:#}); using XTest with XTestGrabControl"
                    );
                }
            }
        }
        let want_uinput = self.should_use_uinput();
        if want_uinput != self.using_uinput {
            if self.using_uinput {
                if let Some(u) = &mut self.uinput {
                    u.release_all();
                }
            } else {
                self.release_xtest_all();
            }
            self.using_uinput = want_uinput;
        }
    }

    #[cfg(test)]
    pub fn mpx_master_ids(&self) -> Option<(i32, i32)> {
        self.mpx
            .as_ref()
            .map(|m| (m.master_pointer_id, m.master_keyboard_id))
    }

    pub fn apply(&mut self, input: &Input, sources: &[Source]) {
        if matches!(input, Input::ReleaseAll) {
            if let Some(u) = &mut self.uinput {
                u.release_all();
            }
            self.release_xtest_all();
            return;
        }
        if self.display_asleep
            && self
                .last_dpms_wake
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            let _ = self.display.wake_display();
            self.last_dpms_wake = Some(Instant::now());
        }
        let source_id = match input {
            Input::Motion { source, .. }
            | Input::Button { source, .. }
            | Input::Key { source, .. }
            | Input::Touch {
                source,
                phase: TouchPhase::Down | TouchPhase::Motion,
                ..
            } => Some(*source),
            Input::Touch {
                phase: TouchPhase::Up | TouchPhase::Cancel | TouchPhase::Frame,
                ..
            }
            | Input::GamepadConnect { .. }
            | Input::GamepadState { .. }
            | Input::GamepadDisconnect { .. }
            | Input::ReleaseAll => None,
        };
        let source = source_id.and_then(|id| sources.iter().find(|s| s.id == id));
        if source_id.is_some() && source.is_none() {
            return;
        }
        // Route touchscreen events exclusively through the dedicated /dev/uinput MT Type-B
        // virtual touchscreen device (XTest has no touch protocol and must stay pointer-only).
        if let Input::Touch {
            id,
            phase,
            x,
            y,
            major,
            minor,
            orientation,
            pressure,
            ..
        } = input
        {
            if !self.isolated
                && self.uinput_mode != InputBackendMode::ForceXTest
                && self.uinput.is_none()
                && !self.uinput_attempted
            {
                self.uinput_attempted = true;
                match crate::uinput::UinputSink::open() {
                    Ok(dev) => {
                        eprintln!("Touch input received: enabled /dev/uinput virtual touchscreen");
                        self.uinput = Some(dev);
                    }
                    Err(e) => {
                        eprintln!(
                            "Touch input received but /dev/uinput is unavailable ({e:#}); grant uinput access for native X11 touchscreen support"
                        );
                    }
                }
            }
            if !self.isolated
                && !self.screen_locked
                && matches!(phase, TouchPhase::Down)
                && let Some(s) = source
                && s.kind == "window"
            {
                let _ = self.raise_window(s.id);
            }
            if let Some(u) = &mut self.uinput
                && u.ensure_touchscreen()
            {
                let (root_w, root_h) = unsafe {
                    (
                        (self.display.x.XDisplayWidth)(self.display.raw, self.display.screen)
                            .max(1) as u32,
                        (self.display.x.XDisplayHeight)(self.display.raw, self.display.screen)
                            .max(1) as u32,
                    )
                };
                let props = crate::uinput::TouchContactProps {
                    major: *major,
                    minor: *minor,
                    orientation: *orientation,
                    pressure: *pressure,
                };
                match phase {
                    TouchPhase::Down => {
                        let s = source.unwrap();
                        let root_x = s.x + (*x).clamp(0, s.width.saturating_sub(1) as i32);
                        let root_y = s.y + (*y).clamp(0, s.height.saturating_sub(1) as i32);
                        let _ = u.touch_down(*id, root_x, root_y, root_w, root_h, props);
                    }
                    TouchPhase::Motion => {
                        let s = source.unwrap();
                        let root_x = s.x + (*x).clamp(0, s.width.saturating_sub(1) as i32);
                        let root_y = s.y + (*y).clamp(0, s.height.saturating_sub(1) as i32);
                        let _ = u.touch_motion(*id, root_x, root_y, root_w, root_h, props);
                    }
                    TouchPhase::Up => {
                        let _ = u.touch_up(*id);
                    }
                    TouchPhase::Cancel => {
                        u.touch_cancel();
                    }
                    TouchPhase::Frame => {
                        let _ = u.touch_frame();
                    }
                }
            }
            return;
        }
        let use_uinput = self.should_use_uinput();
        if use_uinput != self.using_uinput {
            if self.using_uinput {
                if let Some(u) = &mut self.uinput {
                    u.release_all();
                }
            } else {
                self.release_xtest_all();
            }
            self.using_uinput = use_uinput;
        }
        if use_uinput {
            let mut uinput_err: Option<anyhow::Error> = None;
            let (root_w, root_h) = unsafe {
                (
                    (self.display.x.XDisplayWidth)(self.display.raw, self.display.screen).max(1)
                        as u32,
                    (self.display.x.XDisplayHeight)(self.display.raw, self.display.screen).max(1)
                        as u32,
                )
            };
            match input {
                Input::Motion { x, y, .. } => {
                    let s = source.unwrap();
                    let root_x = s.x + (*x).clamp(0, s.width.saturating_sub(1) as i32);
                    let root_y = s.y + (*y).clamp(0, s.height.saturating_sub(1) as i32);
                    self.last_pointer_pos = Some((root_x, root_y));
                    if let Some(u) = &mut self.uinput
                        && let Err(e) = u.move_abs(root_x, root_y, root_w, root_h)
                    {
                        uinput_err = Some(e);
                    }
                }
                Input::Button { button, down, .. } if (1..=9).contains(button) => {
                    if let Some(u) = &mut self.uinput
                        && let Err(e) = u.button(*button, *down)
                    {
                        uinput_err = Some(e);
                    }
                }
                Input::Key { keysym, down, .. } => {
                    let x11_code =
                        unsafe { (self.display.x.XKeysymToKeycode)(self.display.raw, *keysym) }
                            as u32;
                    let evdev = crate::uinput::x11_keycode_to_evdev(x11_code)
                        .or_else(|| crate::uinput::keysym_to_evdev(*keysym));
                    if let Some(code) = evdev
                        && let Some(u) = &mut self.uinput
                        && let Err(e) = u.key(code, *down)
                    {
                        uinput_err = Some(e);
                    }
                }
                _ => (),
            }
            if let Some(e) = uinput_err {
                eprintln!("/dev/uinput injection failed ({e:#}); falling back to XTest");
                self.uinput = None;
                self.using_uinput = false;
            } else {
                return;
            }
        }
        unsafe {
            if !self.isolated
                && !self.screen_locked
                && let Some(source) = source
                && source.kind == "window"
                && !self.raise_window(source.id)
            {
                return;
            }
            let d = &self.display;
            match input {
                Input::Motion { x, y, .. } => {
                    let s = source.unwrap();
                    let root_x = s.x + (*x).clamp(0, s.width.saturating_sub(1) as i32);
                    let root_y = s.y + (*y).clamp(0, s.height.saturating_sub(1) as i32);
                    self.last_pointer_pos = Some((root_x, root_y));
                    if self.isolated {
                        let occluded = d.is_occluded_by_viewer(root_x, root_y);
                        self.last_motion_occluded = occluded;
                        if occluded {
                            return;
                        }
                    }
                    let _xext = lock_xext();
                    if let Some(mpx) = &self.mpx {
                        let mut axes = [root_x, root_y];
                        (self.test.XTestFakeDeviceMotionEvent)(
                            d.raw,
                            mpx.slave_pointer,
                            0,
                            0,
                            axes.as_mut_ptr(),
                            2,
                            0,
                        );
                    } else {
                        (self.test.XTestFakeMotionEvent)(d.raw, d.screen, root_x, root_y, 0);
                    }
                }
                Input::Button { button, down, .. } if (1..=9).contains(button) => {
                    let s = source.unwrap();
                    if *down {
                        if self.isolated {
                            let occluded = self.last_motion_occluded
                                || self
                                    .last_pointer_pos
                                    .is_some_and(|(rx, ry)| d.is_occluded_by_viewer(rx, ry));
                            if occluded {
                                return;
                            }
                        }
                        if let Some(mpx) = &self.mpx {
                            if s.kind == "window" {
                                let obstructed = self.last_pointer_pos.is_some_and(|(rx, ry)| {
                                    d.topmost_root_child_at(rx, ry) != d.top_level_frame(s.id)
                                });
                                if obstructed && !d.overlaps_any_viewer(s.x, s.y, s.width, s.height)
                                {
                                    self.raise_window(s.id);
                                }
                                let _xext = lock_xext();
                                (mpx.xi2.XISetFocus)(
                                    d.raw,
                                    mpx.master_keyboard_id,
                                    s.id,
                                    xlib::CurrentTime,
                                );
                            } else if let Some((rx, ry)) = self.last_pointer_pos
                                && let Some(win) = d.client_window_at(rx, ry)
                            {
                                let _xext = lock_xext();
                                (mpx.xi2.XISetFocus)(
                                    d.raw,
                                    mpx.master_keyboard_id,
                                    win,
                                    xlib::CurrentTime,
                                );
                            }
                            let _xext = lock_xext();
                            (self.test.XTestFakeDeviceButtonEvent)(
                                d.raw,
                                mpx.slave_pointer,
                                *button,
                                1,
                                ptr::null_mut(),
                                0,
                                0,
                            );
                        } else {
                            if !self.screen_locked && s.kind == "window" {
                                if self.isolated
                                    && !d.overlaps_any_viewer(s.x, s.y, s.width, s.height)
                                    && !self.raise_window(s.id)
                                {
                                    return;
                                }
                                (d.x.XSetInputFocus)(
                                    d.raw,
                                    s.id,
                                    xlib::RevertToPointerRoot,
                                    xlib::CurrentTime,
                                );
                            }
                            let _xext = lock_xext();
                            (self.test.XTestFakeButtonEvent)(d.raw, *button, 1, 0);
                        }
                        self.buttons.insert(*button);
                    } else {
                        if self.isolated && !self.buttons.contains(button) {
                            return;
                        }
                        let _xext = lock_xext();
                        if let Some(mpx) = &self.mpx {
                            (self.test.XTestFakeDeviceButtonEvent)(
                                d.raw,
                                mpx.slave_pointer,
                                *button,
                                0,
                                ptr::null_mut(),
                                0,
                                0,
                            );
                        } else {
                            (self.test.XTestFakeButtonEvent)(d.raw, *button, 0, 0);
                        }
                        self.buttons.remove(button);
                    }
                }
                Input::Key { keysym, down, .. } => {
                    let s = source.unwrap();
                    let code = (d.x.XKeysymToKeycode)(d.raw, *keysym) as u32;
                    if code > 0 {
                        if let Some(mpx) = &self.mpx {
                            let _xext = lock_xext();
                            if *down && !self.screen_locked && s.kind == "window" {
                                (mpx.xi2.XISetFocus)(
                                    d.raw,
                                    mpx.master_keyboard_id,
                                    s.id,
                                    xlib::CurrentTime,
                                );
                            }
                            (self.test.XTestFakeDeviceKeyEvent)(
                                d.raw,
                                mpx.slave_keyboard,
                                code,
                                i32::from(*down),
                                ptr::null_mut(),
                                0,
                                0,
                            );
                        } else {
                            if *down && !self.screen_locked && s.kind == "window" {
                                (d.x.XSetInputFocus)(
                                    d.raw,
                                    s.id,
                                    xlib::RevertToPointerRoot,
                                    xlib::CurrentTime,
                                );
                            }
                            let _xext = lock_xext();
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
                        }
                        if *down {
                            self.keys.insert(code);
                        } else {
                            self.keys.remove(&code);
                        }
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
        if let Some(mut mpx) = self.mpx.take() {
            mpx.release(&self.display, &self.test);
        }
    }
}

struct PickGrabGuard<'a> {
    display: &'a Display,
    cursor: u64,
    escape_keycode: i32,
}

impl Drop for PickGrabGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            (self.display.x.XUngrabPointer)(self.display.raw, xlib::CurrentTime);
            if self.escape_keycode > 0 {
                (self.display.x.XUngrabKey)(
                    self.display.raw,
                    self.escape_keycode,
                    xlib::AnyModifier,
                    self.display.root(),
                );
            }
            if self.cursor != 0 {
                (self.display.x.XFreeCursor)(self.display.raw, self.cursor);
            }
            (self.display.x.XFlush)(self.display.raw);
        }
    }
}

/// Interactively pick a local X11 window with a crosshair cursor (`XGrabPointer`).
pub fn pick_window() -> Result<u64> {
    pick_window_on_display(None)
}

pub(crate) fn pick_window_on_display(display_name: Option<&str>) -> Result<u64> {
    pick_window_on_display_with_ready(display_name, || {})
}

fn pick_window_on_display_with_ready(
    display_name: Option<&str>,
    on_grabbed: impl FnOnce(),
) -> Result<u64> {
    const XC_CROSSHAIR: u32 = 34;
    const XK_ESCAPE: u64 = 0xff1b;
    let display = Display::open_named(display_name)?;
    let root = display.root();
    let picked_subwindow = unsafe {
        let cursor = (display.x.XCreateFontCursor)(display.raw, XC_CROSSHAIR);
        let mut status = xlib::AlreadyGrabbed;
        for _ in 0..20 {
            status = (display.x.XGrabPointer)(
                display.raw,
                root,
                0,
                (xlib::ButtonPressMask | xlib::ButtonReleaseMask) as u32,
                xlib::GrabModeSync,
                xlib::GrabModeAsync,
                0,
                cursor,
                xlib::CurrentTime,
            );
            if status == xlib::GrabSuccess {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if status != xlib::GrabSuccess {
            if cursor != 0 {
                (display.x.XFreeCursor)(display.raw, cursor);
            }
            bail!("could not grab X11 pointer to pick a window (status {status})");
        }
        let escape_keycode = (display.x.XKeysymToKeycode)(display.raw, XK_ESCAPE) as i32;
        if escape_keycode > 0 {
            (display.x.XGrabKey)(
                display.raw,
                escape_keycode,
                xlib::AnyModifier,
                root,
                0,
                xlib::GrabModeAsync,
                xlib::GrabModeAsync,
            );
        }
        let _guard = PickGrabGuard {
            display: &display,
            cursor,
            escape_keycode,
        };
        (display.x.XSync)(display.raw, 0);
        on_grabbed();
        eprintln!("Click a window to mirror (right-click or Esc to cancel)...");
        let mut picked: Option<u64> = None;
        let mut buttons_down = 0i32;
        loop {
            (display.x.XAllowEvents)(display.raw, xlib::SyncPointer, xlib::CurrentTime);
            let mut event: xlib::XEvent = std::mem::zeroed();
            (display.x.XMaskEvent)(
                display.raw,
                xlib::ButtonPressMask | xlib::ButtonReleaseMask | xlib::KeyPressMask,
                &mut event,
            );
            match event.get_type() {
                xlib::KeyPress => {
                    let sym = (display.x.XLookupKeysym)(&mut event.key, 0);
                    if sym == XK_ESCAPE {
                        bail!("window selection cancelled");
                    }
                }
                xlib::ButtonPress => {
                    if event.button.button != 1 {
                        bail!("window selection cancelled");
                    }
                    if picked.is_none() {
                        picked = Some(event.button.subwindow);
                    }
                    buttons_down += 1;
                }
                xlib::ButtonRelease => {
                    if buttons_down > 0 {
                        buttons_down -= 1;
                    }
                    if buttons_down == 0 && picked.is_some() {
                        break;
                    }
                }
                _ => (),
            }
        }
        picked.unwrap_or(0)
    };
    let window = display.resolve_client_window(picked_subwindow)?;
    eprintln!("Picked window 0x{window:x}");
    Ok(window)
}

#[derive(Default)]
struct Xi2TouchValuators {
    major_num: Option<i32>,
    minor_num: Option<i32>,
    orientation_num: Option<i32>,
    pressure_num: Option<i32>,
    pressure_min: f64,
    pressure_max: f64,
}

struct Xi2TouchState {
    xi2: xinput2::XInput2,
    opcode: i32,
    direct_devices: HashMap<i32, Xi2TouchValuators>,
}

impl Xi2TouchState {
    fn open(display: &Display, window: u64) -> Option<Self> {
        let mut opcode = 0;
        let mut event = 0;
        let mut error = 0;
        let has_xi = unsafe {
            (display.x.XQueryExtension)(
                display.raw,
                c"XInputExtension".as_ptr(),
                &mut opcode,
                &mut event,
                &mut error,
            ) != 0
        };
        if !has_xi {
            return None;
        }
        let xi2 = xinput2::XInput2::open().ok()?;
        let mut major = 2;
        let mut minor = 2;
        let rc = {
            let _xext = lock_xext();
            unsafe { (xi2.XIQueryVersion)(display.raw, &mut major, &mut minor) }
        };
        if rc != 0 || major < 2 || (major == 2 && minor < 2) {
            return None;
        }
        let mut state = Self {
            xi2,
            opcode,
            direct_devices: HashMap::new(),
        };
        state.refresh_and_select(display, window);
        Some(state)
    }

    fn refresh_and_select(&mut self, display: &Display, window: u64) {
        self.direct_devices.clear();
        let atom_major = display.atom("Abs MT Touch Major");
        let atom_minor = display.atom("Abs MT Touch Minor");
        let atom_orient = display.atom("Abs MT Orientation");
        let atom_pressure = display.atom("Abs MT Pressure");

        let _xext = lock_xext();
        unsafe {
            let mut count = 0;
            let devs = (self.xi2.XIQueryDevice)(display.raw, xinput2::XIAllDevices, &mut count);
            if !devs.is_null() {
                for dev in std::slice::from_raw_parts(devs, count.max(0) as usize) {
                    if !matches!(dev._use, xinput2::XISlavePointer | xinput2::XIFloatingSlave)
                        || dev.enabled == 0
                    {
                        continue;
                    }
                    let classes =
                        std::slice::from_raw_parts(dev.classes, dev.num_classes.max(0) as usize);
                    let mut is_direct_touch = false;
                    let mut vals = Xi2TouchValuators::default();
                    for &cls in classes {
                        if cls.is_null() {
                            continue;
                        }
                        if (*cls)._type == xinput2::XITouchClass {
                            let tc = &*(cls as *const xinput2::XITouchClassInfo);
                            if tc.mode == xinput2::XIDirectTouch {
                                is_direct_touch = true;
                            }
                        } else if (*cls)._type == xinput2::XIValuatorClass {
                            let vc = &*(cls as *const xinput2::XIValuatorClassInfo);
                            if vc.label != 0 {
                                if vc.label == atom_major {
                                    vals.major_num = Some(vc.number);
                                } else if vc.label == atom_minor {
                                    vals.minor_num = Some(vc.number);
                                } else if vc.label == atom_orient {
                                    vals.orientation_num = Some(vc.number);
                                } else if vc.label == atom_pressure && vc.max > vc.min {
                                    vals.pressure_num = Some(vc.number);
                                    vals.pressure_min = vc.min;
                                    vals.pressure_max = vc.max;
                                }
                            }
                        }
                    }
                    if is_direct_touch {
                        self.direct_devices.insert(dev.deviceid, vals);
                    }
                }
                (self.xi2.XIFreeDeviceInfo)(devs);
            }

            // Always listen for hierarchy changes on the root window (XIAllDevices) so
            // hotplugged touchscreens trigger XI_HierarchyChanged reliably.
            let mut hier_mask = [0u8; 4];
            let hb = xinput2::XI_HierarchyChanged as usize;
            hier_mask[hb >> 3] |= 1 << (hb & 7);
            let mut root_mask = xinput2::XIEventMask {
                deviceid: xinput2::XIAllDevices,
                mask_len: hier_mask.len() as i32,
                mask: hier_mask.as_mut_ptr(),
            };
            let _ = (self.xi2.XISelectEvents)(display.raw, display.root(), &mut root_mask, 1);

            // Select touch events on XIAllMasterDevices (like Chromium, GTK, and Qt) whenever at
            // least one XIDirectTouch touchscreen exists: Xorg delivers attached-slave touch
            // streams through the master pointer and automatically suppresses legacy pointer
            // emulation (ButtonPress/MotionNotify) on this window, while `dev.sourceid` still lets
            // us filter strictly to `self.direct_devices`. When no touchscreen is present, select
            // an empty mask so non-touch systems incur zero XI2 touch overhead.
            let mut touch_mask = [0u8; 4];
            if !self.direct_devices.is_empty() {
                for ev_type in [
                    xinput2::XI_TouchBegin,
                    xinput2::XI_TouchUpdate,
                    xinput2::XI_TouchEnd,
                ] {
                    let b = ev_type as usize;
                    touch_mask[b >> 3] |= 1 << (b & 7);
                }
            }
            let mut win_mask = xinput2::XIEventMask {
                deviceid: xinput2::XIAllMasterDevices,
                mask_len: touch_mask.len() as i32,
                mask: touch_mask.as_mut_ptr(),
            };
            let _ = (self.xi2.XISelectEvents)(display.raw, window, &mut win_mask, 1);
            (display.x.XFlush)(display.raw);
            if std::env::var_os("IROH_VIEW_TRACE").is_some() {
                eprintln!(
                    "XI2 touch: selected {} direct touchscreen device(s) via XIAllMasterDevices: {:?}",
                    self.direct_devices.len(),
                    self.direct_devices.keys().copied().collect::<Vec<_>>()
                );
            }
        }
    }

    unsafe fn decode_valuators(
        vals: &Xi2TouchValuators,
        state: &xinput2::XIValuatorState,
    ) -> (Option<u32>, Option<u32>, Option<i32>, Option<u16>) {
        if state.mask.is_null() || state.values.is_null() || state.mask_len <= 0 {
            return (None, None, None, None);
        }
        let mask = unsafe { std::slice::from_raw_parts(state.mask, state.mask_len as usize) };
        let mut major = None;
        let mut minor = None;
        let mut orientation = None;
        let mut pressure = None;
        let mut val_idx = 0usize;
        for num in 0..(state.mask_len * 8) {
            let byte = mask[(num >> 3) as usize];
            if (byte & (1 << (num & 7))) == 0 {
                continue;
            }
            let v = unsafe { *state.values.add(val_idx) };
            val_idx += 1;
            if vals.major_num == Some(num) && v >= 0.0 {
                major = Some(v.round() as u32);
            } else if vals.minor_num == Some(num) && v >= 0.0 {
                minor = Some(v.round() as u32);
            } else if vals.orientation_num == Some(num) {
                orientation = Some((v * 10.0).round() as i32);
            } else if vals.pressure_num == Some(num) {
                let norm = ((v - vals.pressure_min) / (vals.pressure_max - vals.pressure_min))
                    .clamp(0.0, 1.0);
                pressure = Some((norm * 1000.0).round() as u16);
            }
        }
        (major, minor, orientation, pressure)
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
    xi2_touch: Option<Xi2TouchState>,
    hand_cursor: Option<u64>,
    hand_active: bool,
    remote_cursor: Option<u64>,
    remote_cursor_enabled: bool,
    overlay_blocks_remote_cursor: bool,
    grabbed: bool,
    mapped: bool,
    obscured: bool,
    wm_hidden: bool,
    last_visible: bool,
    atom_wm_state: u64,
    atom_wm_hidden: u64,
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
                    let xi2_touch = Xi2TouchState::open(&display, window);
                    let atom_wm_state = display.atom("_NET_WM_STATE");
                    let atom_wm_hidden = display.atom("_NET_WM_STATE_HIDDEN");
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
                        xi2_touch,
                        hand_cursor: None,
                        hand_active: false,
                        remote_cursor: None,
                        remote_cursor_enabled: false,
                        overlay_blocks_remote_cursor: false,
                        grabbed: false,
                        mapped: true,
                        obscured: false,
                        wm_hidden: false,
                        last_visible: true,
                        atom_wm_state,
                        atom_wm_hidden,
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
                | xlib::VisibilityChangeMask
                | xlib::PropertyChangeMask
                | xlib::KeyPressMask
                | xlib::KeyReleaseMask
                | xlib::ButtonPressMask
                | xlib::ButtonReleaseMask
                | xlib::PointerMotionMask
                | xlib::EnterWindowMask
                | xlib::LeaveWindowMask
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
            Self::write_window_title(&display, window, title)?;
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
                | xlib::VisibilityChangeMask
                | xlib::PropertyChangeMask
                | xlib::KeyPressMask
                | xlib::KeyReleaseMask
                | xlib::ButtonPressMask
                | xlib::ButtonReleaseMask
                | xlib::PointerMotionMask
                | xlib::EnterWindowMask
                | xlib::LeaveWindowMask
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
            Self::write_window_title(&display, window, title)?;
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
            let xi2_touch = Xi2TouchState::open(&display, window);
            (display.x.XMapWindow)(display.raw, window);
            (display.x.XFlush)(display.raw);
            let atom_wm_state = display.atom("_NET_WM_STATE");
            let atom_wm_hidden = display.atom("_NET_WM_STATE_HIDDEN");
            Ok(Self {
                display,
                gl,
                window,
                glx: Some(glx),
                egl: None,
                context,
                colormap,
                xi2_touch,
                hand_cursor: None,
                hand_active: false,
                remote_cursor: None,
                remote_cursor_enabled: false,
                overlay_blocks_remote_cursor: false,
                grabbed: false,
                mapped: true,
                obscured: false,
                wm_hidden: false,
                last_visible: true,
                atom_wm_state,
                atom_wm_hidden,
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
    fn apply_active_cursor(&mut self) {
        unsafe {
            if self.hand_active {
                let cursor = *self
                    .hand_cursor
                    .get_or_insert_with(|| (self.display.x.XCreateFontCursor)(self.display.raw, 60));
                if cursor != 0 {
                    (self.display.x.XDefineCursor)(self.display.raw, self.window, cursor);
                }
            } else if !self.overlay_blocks_remote_cursor
                && self.remote_cursor_enabled
                && let Some(cursor) = self.remote_cursor
            {
                (self.display.x.XDefineCursor)(self.display.raw, self.window, cursor);
            } else {
                (self.display.x.XUndefineCursor)(self.display.raw, self.window);
            }
            (self.display.x.XFlush)(self.display.raw);
        }
    }
    pub fn set_pointer_hand(&mut self, hand: bool) {
        if self.hand_active == hand {
            return;
        }
        self.hand_active = hand;
        self.apply_active_cursor();
    }
    pub fn set_overlay_cursor_override(&mut self, active: bool) {
        if self.overlay_blocks_remote_cursor == active {
            return;
        }
        self.overlay_blocks_remote_cursor = active;
        self.apply_active_cursor();
    }
    pub fn set_remote_cursor_enabled(&mut self, enabled: bool) {
        if self.remote_cursor_enabled == enabled {
            return;
        }
        self.remote_cursor_enabled = enabled;
        self.apply_active_cursor();
    }
    pub fn set_remote_cursor_rgba(
        &mut self,
        width: u16,
        height: u16,
        xhot: u16,
        yhot: u16,
        rgba: &[u8],
    ) -> bool {
        let Ok(cursor) = self
            .display
            .create_rgba_cursor(width, height, xhot, yhot, rgba)
        else {
            return false;
        };
        let old = self.remote_cursor.replace(cursor);
        self.apply_active_cursor();
        if let Some(old) = old
            && old != 0
        {
            unsafe {
                (self.display.x.XFreeCursor)(self.display.raw, old);
                (self.display.x.XFlush)(self.display.raw);
            }
        }
        true
    }
    pub fn has_native_remote_cursor(&self) -> bool {
        self.remote_cursor_enabled && self.remote_cursor.is_some()
    }
    pub fn is_grabbed(&self) -> bool {
        self.grabbed
    }
    pub fn set_fullscreen(&self, fullscreen: bool) {
        unsafe {
            let state_atom = self.display.atom("_NET_WM_STATE");
            let fs_atom = self.display.atom("_NET_WM_STATE_FULLSCREEN");
            if state_atom == 0 || fs_atom == 0 {
                return;
            }
            let mut event: xlib::XEvent = std::mem::zeroed();
            event.client_message.type_ = xlib::ClientMessage;
            event.client_message.window = self.window;
            event.client_message.message_type = state_atom;
            event.client_message.format = 32;
            event.client_message.data.set_long(0, i64::from(fullscreen));
            event.client_message.data.set_long(1, fs_atom as i64);
            event.client_message.data.set_long(2, 0);
            event.client_message.data.set_long(3, 1); // normal application source
            (self.display.x.XSendEvent)(
                self.display.raw,
                self.display.root(),
                0,
                xlib::SubstructureRedirectMask | xlib::SubstructureNotifyMask,
                &mut event,
            );
            (self.display.x.XFlush)(self.display.raw);
        }
    }
    fn write_window_title(display: &Display, window: u64, title: &str) -> Result<()> {
        let clean = title.replace('\0', "");
        let name = CString::new(clean.as_str())?;
        unsafe {
            (display.x.XStoreName)(display.raw, window, name.as_ptr());
            let net_wm_name = display.atom("_NET_WM_NAME");
            let utf8_string = display.atom("UTF8_STRING");
            if net_wm_name != 0 && utf8_string != 0 {
                (display.x.XChangeProperty)(
                    display.raw,
                    window,
                    net_wm_name,
                    utf8_string,
                    8,
                    xlib::PropModeReplace,
                    clean.as_ptr(),
                    clean.len() as libc::c_int,
                );
            }
        }
        Ok(())
    }

    pub fn set_title(&self, title: &str) {
        if Self::write_window_title(&self.display, self.window, title).is_ok() {
            unsafe {
                (self.display.x.XFlush)(self.display.raw);
            }
        }
    }
    pub fn grab_input(&mut self) -> Result<()> {
        if self.grabbed {
            return Ok(());
        }
        self.display.grab_window_input(self.window)?;
        self.grabbed = true;
        Ok(())
    }
    pub fn ungrab_input(&mut self) {
        self.display.ungrab_window_input();
        self.grabbed = false;
    }
    pub fn connection_fd(&self) -> i32 {
        unsafe { (self.display.x.XConnectionNumber)(self.display.raw) }
    }
    pub fn dpi_scale(&self) -> f32 {
        self.display.window_dpi_scale(self.window)
    }
    pub fn has_pending_events(&self) -> bool {
        unsafe { (self.display.x.XPending)(self.display.raw) > 0 }
    }
    fn push_visibility_if_changed(
        &mut self,
        out: &mut Vec<crate::wayland_viewer::WindowEvent>,
    ) {
        let visible = self.mapped && !self.obscured && !self.wm_hidden;
        if visible != self.last_visible {
            self.last_visible = visible;
            out.push(crate::wayland_viewer::WindowEvent::Visibility(visible));
        }
    }
    pub fn window_events(&mut self) -> Vec<crate::wayland_viewer::WindowEvent> {
        use crate::wayland_viewer::WindowEvent;
        let mut out = Vec::new();
        // CRITICAL libX11 invariant: XNextEvent() frees any previously unclaimed
        // XGenericEventCookie data (`_XFreeEventCookies`). We MUST call XGetEventData() and
        // XFreeEventData() immediately for each GenericEvent BEFORE calling XNextEvent() again,
        // otherwise multi-touch batches (e.g. 2-finger pinch-to-zoom) lose all earlier touch
        // events in the same XPending drain.
        unsafe {
            while (self.display.x.XPending)(self.display.raw) > 0 {
                let mut e: xlib::XEvent = std::mem::zeroed();
                (self.display.x.XNextEvent)(self.display.raw, &mut e);
                let kind = e.get_type();
                let ev = match kind {
                    xlib::ClientMessage => Some(WindowEvent::Close),
                    xlib::Expose => {
                        self.mapped = true;
                        self.obscured = false;
                        self.push_visibility_if_changed(&mut out);
                        Some(WindowEvent::Expose)
                    }
                    xlib::MapNotify => {
                        self.mapped = true;
                        self.obscured = false;
                        self.push_visibility_if_changed(&mut out);
                        Some(WindowEvent::Expose)
                    }
                    xlib::ConfigureNotify => {
                        self.width = e.configure.width.max(1) as u32;
                        self.height = e.configure.height.max(1) as u32;
                        Some(WindowEvent::Configure)
                    }
                    xlib::UnmapNotify => {
                        self.mapped = false;
                        self.push_visibility_if_changed(&mut out);
                        Some(WindowEvent::Unmap)
                    }
                    xlib::VisibilityNotify => {
                        self.obscured = e.visibility.state == xlib::VisibilityFullyObscured;
                        self.push_visibility_if_changed(&mut out);
                        None
                    }
                    xlib::PropertyNotify => {
                        if self.atom_wm_state != 0
                            && self.atom_wm_hidden != 0
                            && e.property.atom == self.atom_wm_state
                        {
                            self.wm_hidden = self
                                .display
                                .longs(self.window, "_NET_WM_STATE")
                                .contains(&self.atom_wm_hidden);
                            self.push_visibility_if_changed(&mut out);
                        }
                        None
                    }
                    xlib::FocusIn => Some(WindowEvent::FocusIn),
                    xlib::FocusOut => Some(WindowEvent::FocusOut {
                        synthetic_grab: e.focus_change.mode == xlib::NotifyUngrab
                            || (self.grabbed && e.focus_change.mode == xlib::NotifyGrab),
                    }),
                    xlib::EnterNotify => Some(WindowEvent::Enter),
                    xlib::LeaveNotify => Some(WindowEvent::Leave),
                    xlib::MotionNotify => Some(WindowEvent::Motion {
                        x: e.motion.x,
                        y: e.motion.y,
                    }),
                    xlib::ButtonPress | xlib::ButtonRelease => Some(WindowEvent::Button {
                        button: e.button.button,
                        down: kind == xlib::ButtonPress,
                        x: e.button.x,
                        y: e.button.y,
                        state: e.button.state,
                    }),
                    xlib::KeyPress | xlib::KeyRelease => {
                        let keysym = (self.display.x.XLookupKeysym)(&mut e.key, 0);
                        Some(WindowEvent::Key {
                            keysym,
                            keycode: e.key.keycode,
                            state: e.key.state,
                            down: kind == xlib::KeyPress,
                            time: e.key.time as u32,
                        })
                    }
                    xlib::GenericEvent => {
                        let mut cookie = e.generic_event_cookie;
                        let mut touch_ev = None;
                        let mut refresh_hier = false;
                        if let Some(xi) = self.xi2_touch.as_ref()
                            && cookie.extension == xi.opcode
                        {
                            let _xext = lock_xext();
                            if (self.display.x.XGetEventData)(self.display.raw, &mut cookie) != 0 {
                                match cookie.evtype {
                                    xinput2::XI_HierarchyChanged => {
                                        refresh_hier = true;
                                    }
                                    xinput2::XI_TouchBegin
                                    | xinput2::XI_TouchUpdate
                                    | xinput2::XI_TouchEnd => {
                                        if !cookie.data.is_null() {
                                            let dev =
                                                &*(cookie.data as *const xinput2::XIDeviceEvent);
                                            if let Some(vals) = xi.direct_devices.get(&dev.sourceid)
                                            {
                                                let phase = match cookie.evtype {
                                                    xinput2::XI_TouchBegin => TouchPhase::Down,
                                                    xinput2::XI_TouchUpdate => TouchPhase::Motion,
                                                    _ => TouchPhase::Up,
                                                };
                                                let (major, minor, orientation, pressure) =
                                                    Xi2TouchState::decode_valuators(
                                                        vals,
                                                        &dev.valuators,
                                                    );
                                                touch_ev = Some(WindowEvent::Touch {
                                                    id: dev.detail,
                                                    phase,
                                                    x: dev.event_x.round() as i32,
                                                    y: dev.event_y.round() as i32,
                                                    major,
                                                    minor,
                                                    orientation,
                                                    pressure,
                                                });
                                            }
                                        }
                                    }
                                    _ => (),
                                }
                                (self.display.x.XFreeEventData)(self.display.raw, &mut cookie);
                            }
                        }
                        if refresh_hier
                            && let Some(xi) = self.xi2_touch.as_mut()
                        {
                            xi.refresh_and_select(&self.display, self.window);
                        }
                        if let Some(te) = touch_ev {
                            out.push(te);
                            out.push(WindowEvent::Touch {
                                id: 0,
                                phase: TouchPhase::Frame,
                                x: 0,
                                y: 0,
                                major: None,
                                minor: None,
                                orientation: None,
                                pressure: None,
                            });
                        }
                        None
                    }
                    _ => None,
                };
                if let Some(ev) = ev {
                    out.push(ev);
                }
            }
        }
        out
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
        self.ungrab_input();
        drop(self.egl.take());
        unsafe {
            if let Some(glx) = &self.glx {
                (glx.glXMakeCurrent)(self.display.raw, 0, ptr::null_mut());
                (glx.glXDestroyContext)(self.display.raw, self.context);
            }
            if let Some(cursor) = self.hand_cursor.take()
                && cursor != 0
            {
                (self.display.x.XFreeCursor)(self.display.raw, cursor);
            }
            if let Some(cursor) = self.remote_cursor.take()
                && cursor != 0
            {
                (self.display.x.XFreeCursor)(self.display.raw, cursor);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::fd::FromRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    struct XvfbGuard {
        child: Child,
        display: String,
    }

    impl Drop for XvfbGuard {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let num = self.display.trim_start_matches(':');
            let _ = std::fs::remove_file(format!("/tmp/.X{num}-lock"));
            let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{num}"));
        }
    }

    fn spawn_xvfb() -> Option<XvfbGuard> {
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return None;
        }
        let read_fd = fds[0];
        let write_fd = fds[1];
        let mut cmd = Command::new("Xvfb");
        cmd.args([
            "-noreset",
            "-screen",
            "0",
            "1280x720x24",
            "-displayfd",
            &write_fd.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(write_fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn();
        unsafe { libc::close(write_fd) };
        let Ok(mut child) = child else {
            unsafe { libc::close(read_fd) };
            return None;
        };
        let mut reader = BufReader::new(unsafe { std::fs::File::from_raw_fd(read_fd) });
        let mut buf = String::new();
        let _ = reader.read_line(&mut buf);
        let num = buf.trim();
        if num.is_empty() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        Some(XvfbGuard {
            child,
            display: format!(":{num}"),
        })
    }

    fn create_test_window(display: &Display, x: i32, y: i32, w: u32, h: u32, class: &str) -> u64 {
        unsafe {
            let win = (display.x.XCreateSimpleWindow)(
                display.raw,
                display.root(),
                x,
                y,
                w,
                h,
                0,
                0,
                0,
            );
            (display.x.XSelectInput)(
                display.raw,
                win,
                xlib::PointerMotionMask
                    | xlib::ButtonPressMask
                    | xlib::ButtonReleaseMask
                    | xlib::KeyPressMask
                    | xlib::KeyReleaseMask,
            );
            let class_c = CString::new(class).unwrap();
            let mut hint = xlib::XClassHint {
                res_name: class_c.as_ptr().cast_mut(),
                res_class: class_c.as_ptr().cast_mut(),
            };
            (display.x.XSetClassHint)(display.raw, win, &mut hint);
            (display.x.XMapWindow)(display.raw, win);
            (display.x.XSync)(display.raw, 0);
            win
        }
    }

    fn list_mpx_master_names(display: &Display) -> Vec<String> {
        let _xext = lock_xext();
        let xi2 = xinput2::XInput2::open().unwrap();
        unsafe {
            let mut count = 0;
            let devs = (xi2.XIQueryDevice)(display.raw, xinput2::XIAllDevices, &mut count);
            assert!(!devs.is_null());
            let mut names = Vec::new();
            for dev in std::slice::from_raw_parts(devs, count.max(0) as usize) {
                if dev._use == xinput2::XIMasterPointer && !dev.name.is_null() {
                    names.push(CStr::from_ptr(dev.name).to_string_lossy().into_owned());
                }
            }
            (xi2.XIFreeDeviceInfo)(devs);
            names
        }
    }

    #[test]
    fn reusable_mpx_master_name_matches_canonical_and_legacy_masters() {
        assert!(is_reusable_mpx_master_name("iroh-view pointer"));
        assert!(is_reusable_mpx_master_name("iroh-view-12345-1 pointer"));
        assert!(is_reusable_mpx_master_name("iroh-view-999 pointer"));
        assert!(!is_reusable_mpx_master_name("Virtual core pointer"));
        assert!(!is_reusable_mpx_master_name("iroh-view keyboard"));
    }

    #[test]
    fn mpx_isolated_input_and_occlusion_guard_on_xvfb() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping live MPX test");
            return;
        };
        let observer = Display::open_named(Some(&xvfb.display)).unwrap();

        let target_win = create_test_window(&observer, 50, 50, 300, 200, "TargetApp");
        let viewer_win = create_test_window(&observer, 450, 50, 300, 200, "IrohView");

        // Park primary core pointer and keyboard focus on the viewer window.
        let test_ext = xtest::Xf86vmode::open().unwrap();
        unsafe {
            {
                let _xext = lock_xext();
                (test_ext.XTestFakeMotionEvent)(observer.raw, observer.screen, 550, 150, 0);
            }
            (observer.x.XSetInputFocus)(
                observer.raw,
                viewer_win,
                xlib::RevertToPointerRoot,
                xlib::CurrentTime,
            );
            (observer.x.XSync)(observer.raw, 0);
            // Drain initial events.
            while (observer.x.XPending)(observer.raw) > 0 {
                let mut e: xlib::XEvent = std::mem::zeroed();
                (observer.x.XNextEvent)(observer.raw, &mut e);
            }
        }

        let source = Source {
            id: target_win,
            title: "Target".into(),
            app: "TargetApp".into(),
            kind: "window".into(),
            x: 50,
            y: 50,
            width: 300,
            height: 200,
            parent: None,
            primary: false,
            refresh_hz: None,
        };

        let mut sink = InputSink::new_on_display(Some(&xvfb.display), true, false).unwrap();
        let first_ids = sink
            .mpx_master_ids()
            .expect("MPX master pair should be created on Xvfb");
        assert!(
            list_mpx_master_names(&observer)
                .iter()
                .any(|n| n == "iroh-view pointer"),
            "canonical reusable iroh-view master should be created"
        );

        // Send motion, click, and key press to target window via isolated MPX.
        sink.apply(
            &Input::Motion {
                source: target_win,
                x: 100,
                y: 80,
            },
            std::slice::from_ref(&source),
        );
        sink.apply(
            &Input::Button {
                source: target_win,
                button: 1,
                down: true,
            },
            std::slice::from_ref(&source),
        );
        sink.apply(
            &Input::Button {
                source: target_win,
                button: 1,
                down: false,
            },
            std::slice::from_ref(&source),
        );
        sink.apply(
            &Input::Key {
                source: target_win,
                keysym: b'a' as u64,
                down: true,
            },
            std::slice::from_ref(&source),
        );
        sink.apply(
            &Input::Key {
                source: target_win,
                keysym: b'a' as u64,
                down: false,
            },
            std::slice::from_ref(&source),
        );

        std::thread::sleep(Duration::from_millis(50));
        let mut target_clicks = Vec::new();
        let mut target_keys = 0u32;
        let mut viewer_events = 0u32;
        unsafe {
            (observer.x.XSync)(observer.raw, 0);
            while (observer.x.XPending)(observer.raw) > 0 {
                let mut e: xlib::XEvent = std::mem::zeroed();
                (observer.x.XNextEvent)(observer.raw, &mut e);
                match e.get_type() {
                    xlib::ButtonPress => {
                        if e.button.window == target_win {
                            target_clicks.push((e.button.x, e.button.y));
                        } else if e.button.window == viewer_win {
                            viewer_events += 1;
                        }
                    }
                    xlib::KeyPress => {
                        if e.key.window == target_win {
                            target_keys += 1;
                        } else if e.key.window == viewer_win {
                            viewer_events += 1;
                        }
                    }
                    _ => (),
                }
            }
        }
        assert_eq!(
            target_clicks,
            vec![(100, 80)],
            "MPX click should land at exact target-local coordinates"
        );
        assert_eq!(target_keys, 1, "MPX key press should land on target window");
        assert_eq!(viewer_events, 0, "viewer should not receive injected events");

        // Verify primary core pointer did NOT warp and core keyboard focus stayed on viewer.
        unsafe {
            let (mut root_ret, mut child_ret) = (0u64, 0u64);
            let (mut rx, mut ry, mut wx, mut wy, mut mask) = (0, 0, 0, 0, 0);
            assert_ne!(
                (observer.x.XQueryPointer)(
                    observer.raw,
                    observer.root(),
                    &mut root_ret,
                    &mut child_ret,
                    &mut rx,
                    &mut ry,
                    &mut wx,
                    &mut wy,
                    &mut mask,
                ),
                0
            );
            assert_eq!(
                (rx, ry),
                (550, 150),
                "primary core pointer must not warp out of viewer"
            );
            let (mut focus_win, mut revert) = (0u64, 0);
            (observer.x.XGetInputFocus)(observer.raw, &mut focus_win, &mut revert);
            assert_eq!(
                focus_win, viewer_win,
                "primary core keyboard focus must stay on viewer"
            );
        }

        // Now drag viewer window directly over target window and verify occlusion guard drops clicks.
        unsafe {
            (observer.x.XMoveWindow)(observer.raw, viewer_win, 50, 50);
            (observer.x.XRaiseWindow)(observer.raw, viewer_win);
            (observer.x.XSync)(observer.raw, 0);
            while (observer.x.XPending)(observer.raw) > 0 {
                let mut e: xlib::XEvent = std::mem::zeroed();
                (observer.x.XNextEvent)(observer.raw, &mut e);
            }
        }
        assert!(observer.is_occluded_by_viewer(150, 130));
        sink.apply(
            &Input::Motion {
                source: target_win,
                x: 100,
                y: 80,
            },
            std::slice::from_ref(&source),
        );
        sink.apply(
            &Input::Button {
                source: target_win,
                button: 1,
                down: true,
            },
            std::slice::from_ref(&source),
        );
        sink.apply(
            &Input::Button {
                source: target_win,
                button: 1,
                down: false,
            },
            std::slice::from_ref(&source),
        );

        std::thread::sleep(Duration::from_millis(50));
        let mut occluded_clicks = 0u32;
        unsafe {
            (observer.x.XSync)(observer.raw, 0);
            while (observer.x.XPending)(observer.raw) > 0 {
                let mut e: xlib::XEvent = std::mem::zeroed();
                (observer.x.XNextEvent)(observer.raw, &mut e);
                if e.get_type() == xlib::ButtonPress {
                    occluded_clicks += 1;
                }
            }
        }
        assert_eq!(
            occluded_clicks, 0,
            "occlusion guard must suppress clicks when viewer covers target"
        );
        assert_eq!(
            observer.topmost_root_child_at(150, 130),
            Some(viewer_win),
            "target must not be raised above overlapping viewer"
        );

        // Verify resolve_client_window resolves target and rejects IrohView viewer window.
        assert_eq!(observer.resolve_client_window(target_win).unwrap(), target_win);
        assert!(observer.resolve_client_window(viewer_win).is_err());

        // Drop sink: persistent master stays registered (avoiding QTBUG-146876 XIRemoveMaster crash),
        // keyboard focus is cleared, and a subsequent sink reuses the exact same master IDs.
        drop(sink);
        let names = list_mpx_master_names(&observer);
        assert_eq!(
            names.iter().filter(|n| n.as_str() == "iroh-view pointer").count(),
            1,
            "persistent iroh-view master should remain for reuse"
        );
        let sink2 = InputSink::new_on_display(Some(&xvfb.display), true, false).unwrap();
        assert_eq!(
            sink2.mpx_master_ids(),
            Some(first_ids),
            "subsequent InputSink must reuse existing MPX master without hierarchy changes"
        );
        drop(sink2);
    }

    #[test]
    fn mpx_lifecycle_does_not_crash_qt6_clients_on_xvfb() {
        init().unwrap();
        if !std::path::Path::new("/usr/bin/konsole").exists() {
            return;
        }
        let Some(xvfb) = spawn_xvfb() else {
            return;
        };
        let mut konsole = Command::new("/usr/bin/konsole")
            .arg("--nofork")
            .env("DISPLAY", &xvfb.display)
            .env("QT_QPA_PLATFORM", "xcb")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn konsole");
        struct ChildGuard(Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        std::thread::sleep(Duration::from_millis(1200));
        assert!(
            konsole.try_wait().unwrap().is_none(),
            "konsole failed to start on Xvfb"
        );
        let mut guard = ChildGuard(konsole);

        let observer = Display::open_named(Some(&xvfb.display)).unwrap();
        let target_win = create_test_window(&observer, 50, 50, 300, 200, "TargetApp");
        let source = Source {
            id: target_win,
            title: "Target".into(),
            app: "TargetApp".into(),
            kind: "window".into(),
            x: 50,
            y: 50,
            width: 300,
            height: 200,
            parent: None,
            primary: false,
            refresh_hz: None,
        };

        // Run two full open -> input -> close cycles; Qt 6 must survive both without SIGSEGV.
        for cycle in 0..2 {
            let mut sink = InputSink::new_on_display(Some(&xvfb.display), true, false).unwrap();
            assert!(sink.mpx_master_ids().is_some());
            sink.apply(
                &Input::Motion {
                    source: target_win,
                    x: 80,
                    y: 60,
                },
                std::slice::from_ref(&source),
            );
            sink.apply(
                &Input::Button {
                    source: target_win,
                    button: 1,
                    down: true,
                },
                std::slice::from_ref(&source),
            );
            sink.apply(
                &Input::Button {
                    source: target_win,
                    button: 1,
                    down: false,
                },
                std::slice::from_ref(&source),
            );
            drop(sink);
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                guard.0.try_wait().unwrap().is_none(),
                "Qt 6 client (konsole) crashed on MPX cycle {cycle}"
            );
        }
    }

    #[test]
    fn pick_window_selects_clicked_window_and_cancels_on_right_click() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping live pick_window test");
            return;
        };
        let observer = Display::open_named(Some(&xvfb.display)).unwrap();
        let target_win = create_test_window(&observer, 100, 100, 300, 200, "PickTarget");

        // Case 1: Left-click on target_win picks its ID.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let disp_for_click = xvfb.display.clone();
        let clicker = std::thread::spawn(move || {
            if ready_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                return;
            }
            let d = Display::open_named(Some(&disp_for_click)).unwrap();
            let xt = xtest::Xf86vmode::open().unwrap();
            unsafe {
                {
                    let _xext = lock_xext();
                    (xt.XTestFakeMotionEvent)(d.raw, d.screen, 200, 180, 0);
                    (xt.XTestFakeButtonEvent)(d.raw, 1, 1, 0);
                    (xt.XTestFakeButtonEvent)(d.raw, 1, 0, 0);
                }
                (d.x.XSync)(d.raw, 0);
            }
        });
        let picked = pick_window_on_display_with_ready(Some(&xvfb.display), || {
            let _ = ready_tx.send(());
        })
        .unwrap();
        clicker.join().unwrap();
        assert_eq!(picked, target_win);

        // Case 2: Right-click cancels cleanly.
        let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
        let disp_for_cancel = xvfb.display.clone();
        let canceller = std::thread::spawn(move || {
            if cancel_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                return;
            }
            let d = Display::open_named(Some(&disp_for_cancel)).unwrap();
            let xt = xtest::Xf86vmode::open().unwrap();
            unsafe {
                {
                    let _xext = lock_xext();
                    (xt.XTestFakeMotionEvent)(d.raw, d.screen, 200, 180, 0);
                    (xt.XTestFakeButtonEvent)(d.raw, 3, 1, 0);
                    (xt.XTestFakeButtonEvent)(d.raw, 3, 0, 0);
                }
                (d.x.XSync)(d.raw, 0);
            }
        });
        let err = pick_window_on_display_with_ready(Some(&xvfb.display), || {
            let _ = cancel_tx.send(());
        })
        .unwrap_err();
        canceller.join().unwrap();
        assert!(err.to_string().contains("cancelled"), "{err:#}");
    }

    #[test]
    fn restore_window_unminimizes_maximizes_and_wakes_display_on_xvfb() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping live restore/wake test");
            return;
        };
        let display = Display::open_named(Some(&xvfb.display)).unwrap();
        let win = create_test_window(&display, 80, 60, 320, 200, "ActionTargetApp");

        // Unmap (minimize) the window and confirm host status reports WindowMinimized.
        unsafe {
            (display.x.XUnmapWindow)(display.raw, win);
            (display.x.XSync)(display.raw, 0);
        }
        let sel = Selection::Window(win);
        let selected = display.select(&sel).unwrap();
        assert!(selected.is_empty());
        assert!(matches!(
            display.inspect_selection_status(&sel, &selected),
            StreamStatus::WindowMinimized { id, .. } if id == win
        ));

        // Restore without maximize -> window maps again and keeps original size.
        display.restore_window(win, false).unwrap();
        let selected = display.select(&sel).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].width, 320);
        assert_eq!(selected[0].height, 200);
        assert_eq!(
            display.inspect_selection_status(&sel, &selected),
            StreamStatus::Active
        );

        // Unmap again and restore via App selection WITH maximize -> maps and fills Xvfb screen.
        unsafe {
            (display.x.XUnmapWindow)(display.raw, win);
            (display.x.XSync)(display.raw, 0);
        }
        let app_sel = Selection::App("ActionTargetApp".into());
        assert!(matches!(
            display.inspect_selection_status(&app_sel, &[]),
            StreamStatus::AppMinimized { .. }
        ));
        let restored = display.restore_app("ActionTargetApp", true).unwrap();
        assert_eq!(restored, 1);
        let selected = display.select(&app_sel).unwrap();
        assert_eq!(selected.len(), 1);
        let screen_w = unsafe { (display.x.XDisplayWidth)(display.raw, display.screen) as u32 };
        let screen_h = unsafe { (display.x.XDisplayHeight)(display.raw, display.screen) as u32 };
        assert_eq!(selected[0].width, screen_w);
        assert_eq!(selected[0].height, screen_h);

        // Wake display succeeds cleanly (resets screensaver and forces DPMS on when supported).
        display.wake_display().unwrap();
    }

    #[test]
    fn input_grab_routes_wm_system_hotkeys_to_viewer_and_restores_on_ungrab() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping live X11 grab test");
            return;
        };
        let wm = Display::open_named(Some(&xvfb.display)).unwrap();
        let viewer = Display::open_named(Some(&xvfb.display)).unwrap();
        let injector = Display::open_named(Some(&xvfb.display)).unwrap();
        let xt = xtest::Xf86vmode::open().unwrap();

        let viewer_win = create_test_window(&viewer, 40, 40, 320, 240, "IrohView");
        unsafe {
            (viewer.x.XSelectInput)(
                viewer.raw,
                viewer_win,
                xlib::KeyPressMask | xlib::KeyReleaseMask | xlib::FocusChangeMask,
            );
            (viewer.x.XSetInputFocus)(
                viewer.raw,
                viewer_win,
                xlib::RevertToPointerRoot,
                xlib::CurrentTime,
            );
            (viewer.x.XSync)(viewer.raw, 0);
        }

        // Mock WM registers a passive root grab on Super_L (0xffeb), just like i3/GNOME/KDE.
        let super_sym: u64 = 0xffeb;
        let super_code = unsafe { (wm.x.XKeysymToKeycode)(wm.raw, super_sym) };
        assert!(super_code > 0, "Xvfb keymap should have a keycode for Super_L");
        unsafe {
            (wm.x.XSelectInput)(wm.raw, wm.root(), xlib::KeyPressMask | xlib::KeyReleaseMask);
            (wm.x.XGrabKey)(
                wm.raw,
                super_code as i32,
                xlib::AnyModifier,
                wm.root(),
                0,
                xlib::GrabModeAsync,
                xlib::GrabModeAsync,
            );
            (wm.x.XSync)(wm.raw, 0);
        }

        let drain_keypresses = |d: &Display| -> Vec<u32> {
            let mut out = Vec::new();
            unsafe {
                (d.x.XSync)(d.raw, 0);
                while (d.x.XPending)(d.raw) > 0 {
                    let mut e: xlib::XEvent = std::mem::zeroed();
                    (d.x.XNextEvent)(d.raw, &mut e);
                    if e.get_type() == xlib::KeyPress {
                        out.push(e.key.keycode);
                    }
                }
            }
            out
        };
        let wait_for_keypress = |d: &Display, want: u32| -> bool {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if drain_keypresses(d).contains(&want) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        };
        let tap_super = || unsafe {
            {
                let _xext = lock_xext();
                (xt.XTestFakeKeyEvent)(injector.raw, super_code as u32, 1, 0);
                (xt.XTestFakeKeyEvent)(injector.raw, super_code as u32, 0, 0);
            }
            (injector.x.XSync)(injector.raw, 0);
        };

        // 1. Ungrabbed: passive WM grab intercepts Super_L; viewer does NOT receive it.
        let _ = drain_keypresses(&wm);
        let _ = drain_keypresses(&viewer);
        tap_super();
        assert!(
            wait_for_keypress(&wm, super_code as u32),
            "WM passive grab should intercept Super_L while viewer is ungrabbed"
        );
        assert!(
            !drain_keypresses(&viewer).contains(&(super_code as u32)),
            "ungrabbed viewer should not receive WM-grabbed Super_L"
        );

        // 2. Grabbed: active keyboard+pointer grab routes Super_L straight to viewer.
        viewer.grab_window_input(viewer_win).unwrap();
        let _ = drain_keypresses(&wm);
        let _ = drain_keypresses(&viewer);
        tap_super();
        assert!(
            wait_for_keypress(&viewer, super_code as u32),
            "grabbed viewer must receive Super_L directly"
        );
        assert!(
            !drain_keypresses(&wm).contains(&(super_code as u32)),
            "WM must not intercept Super_L while viewer holds active grab"
        );

        // 3. Ungrabbed again: WM regains Super_L.
        viewer.ungrab_window_input();
        let _ = drain_keypresses(&wm);
        let _ = drain_keypresses(&viewer);
        tap_super();
        assert!(
            wait_for_keypress(&wm, super_code as u32),
            "WM must receive Super_L again after viewer ungrabs"
        );
    }

    #[test]
    fn rgba_cursor_sync_round_trips_through_xcursor_and_xfixes_on_xvfb() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping live cursor sync test");
            return;
        };
        let display = Display::open_named(Some(&xvfb.display)).unwrap();
        let win = create_test_window(&display, 40, 40, 240, 180, "CursorSyncTest");
        let source = Source {
            id: win,
            title: "CursorSyncTest".into(),
            app: "CursorSyncTest".into(),
            kind: "window".into(),
            x: 40,
            y: 40,
            width: 240,
            height: 180,
            parent: None,
            primary: false,
            refresh_hz: None,
        };

        // Move core pointer inside `win` so XFixes reports `win`'s defined cursor.
        let xt = xtest::Xf86vmode::open().unwrap();
        unsafe {
            {
                let _xext = lock_xext();
                (xt.XTestFakeMotionEvent)(display.raw, display.screen, 120, 100, 0);
            }
            (display.x.XSync)(display.raw, 0);
        }

        let mut tracker = crate::cursor::CursorTracker::open_named(Some(&xvfb.display)).unwrap();

        // 1. Define a custom 4x4 colored RGBA cursor with hotspot (1, 2) via libXcursor.
        let mut rgba = vec![0u8; 4 * 4 * 4];
        for px in rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&[0xCC, 0x44, 0x22, 0xFF]);
        }
        rgba[0..4].copy_from_slice(&[0x00, 0x00, 0x00, 0x00]); // transparent corner
        let cursor = display.create_rgba_cursor(4, 4, 1, 2, &rgba).unwrap();
        unsafe {
            (display.x.XDefineCursor)(display.raw, win, cursor);
            (display.x.XSync)(display.raw, 0);
        }
        let poll = tracker.poll(std::slice::from_ref(&source)).unwrap();
        let shape = poll.shape.expect("expected initial custom cursor shape");
        assert_eq!((shape.width, shape.height, shape.xhot, shape.yhot), (4, 4, 1, 2));
        assert_eq!(shape.rgba, rgba);
        assert_eq!(poll.pos, Some((120, 100, true)));

        // 2. Replace with a 1x1 fully transparent (hidden) cursor and verify XFixes updates.
        let hidden_rgba = [0u8, 0, 0, 0];
        let hidden_cursor = display
            .create_rgba_cursor(1, 1, 0, 0, &hidden_rgba)
            .unwrap();
        unsafe {
            (display.x.XDefineCursor)(display.raw, win, hidden_cursor);
            (display.x.XFreeCursor)(display.raw, cursor);
            (display.x.XSync)(display.raw, 0);
        }
        let poll2 = tracker.poll(std::slice::from_ref(&source)).unwrap();
        let hidden = poll2.shape.expect("expected updated hidden cursor shape");
        assert_eq!((hidden.width, hidden.height), (1, 1));
        assert_eq!(hidden.rgba, hidden_rgba);

        unsafe {
            (display.x.XUndefineCursor)(display.raw, win);
            (display.x.XFreeCursor)(display.raw, hidden_cursor);
            (display.x.XSync)(display.raw, 0);
        }
    }

    #[test]
    fn xdamage_tracker_detects_draws_skips_static_and_filters_other_monitor() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping live XDamage test");
            return;
        };
        let display = Display::open_named(Some(&xvfb.display)).unwrap();
        // Track only the left half of the 640x480 Xvfb screen (0..320).
        let mut left_tracker =
            X11DamageTracker::open(Some(&xvfb.display), None, Some((0, 0, 320, 480))).unwrap();
        // Drain any initial damage from attaching.
        let _ = left_tracker.poll_damage();
        assert_eq!(
            left_tracker.poll_damage(),
            DamagePoll {
                dirty: false,
                settling: false,
            },
            "static screen with no draws must report no damage"
        );

        // Map & draw inside the RIGHT half (x=400..500): left-half monitor tracker must stay idle
        // both during settle and after settle completes.
        let right_win = create_test_window(&display, 400, 40, 100, 100, "RightMon");
        unsafe {
            (display.x.XClearWindow)(display.raw, right_win);
            (display.x.XSync)(display.raw, 0);
        }
        let p_right = left_tracker.poll_damage();
        assert!(
            !p_right.dirty,
            "damage on another monitor region must not wake left monitor capture"
        );
        std::thread::sleep(MAP_SETTLE_DELAY + Duration::from_millis(5));
        assert!(
            !left_tracker.poll_damage().dirty,
            "mapping on another monitor must not wake left monitor after settle"
        );

        // Map a window inside the LEFT half (x=40..140): MapNotify defers capture during the
        // brief settle window, then reports dirty once settled.
        let left_win = create_test_window(&display, 40, 40, 100, 100, "LeftMon");
        let p_map = left_tracker.poll_damage();
        assert!(
            !p_map.dirty && p_map.settling,
            "fresh MapNotify inside tracked monitor should briefly settle before capture: {p_map:?}"
        );
        std::thread::sleep(MAP_SETTLE_DELAY + Duration::from_millis(5));
        assert_eq!(
            left_tracker.poll_damage(),
            DamagePoll {
                dirty: true,
                settling: false,
            },
            "tracked monitor must report dirty once map settle window completes"
        );

        // Drawing on an already-mapped window wakes capture immediately with 0 ms settle.
        unsafe {
            (display.x.XClearWindow)(display.raw, left_win);
            (display.x.XSync)(display.raw, 0);
        }
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(
            left_tracker.poll_damage(),
            DamagePoll {
                dirty: true,
                settling: false,
            },
            "normal draw without MapNotify must wake capture immediately"
        );
        // Immediately after poll_damage() subtracts damage, a static poll returns false again.
        assert_eq!(
            left_tracker.poll_damage(),
            DamagePoll {
                dirty: false,
                settling: false,
            }
        );
    }

    #[test]
    fn map_settle_gate_defers_workspace_switch_bounds_bursts_and_never_delays_normal_draws() {
        let t0 = Instant::now();
        let mut gate = MapSettleGate::new();

        // 1. Normal draw without map/unmap: immediate dirty, zero settle.
        assert_eq!(
            gate.poll(true, false, t0),
            DamagePoll {
                dirty: true,
                settling: false,
            }
        );
        assert_eq!(
            gate.poll(false, false, t0 + Duration::from_millis(1)),
            DamagePoll {
                dirty: false,
                settling: false,
            }
        );

        // 2. MapNotify on another monitor (no damage in region): settles briefly, never fires dirty.
        let t1 = t0 + Duration::from_millis(10);
        assert_eq!(
            gate.poll(false, true, t1),
            DamagePoll {
                dirty: false,
                settling: true,
            }
        );
        assert_eq!(
            gate.poll(false, false, t1 + MAP_SETTLE_DELAY),
            DamagePoll {
                dirty: false,
                settling: false,
            }
        );

        // 3. Workspace switch with damage inside region: defers for MAP_SETTLE_DELAY, then emits
        // dirty even if no fresh DamageNotify arrives on the post-settle tick.
        let t2 = t1 + Duration::from_millis(50);
        assert_eq!(
            gate.poll(true, true, t2),
            DamagePoll {
                dirty: false,
                settling: true,
            }
        );
        assert_eq!(
            gate.poll(false, false, t2 + MAP_SETTLE_DELAY - Duration::from_millis(1)),
            DamagePoll {
                dirty: false,
                settling: true,
            }
        );
        assert_eq!(
            gate.poll(false, false, t2 + MAP_SETTLE_DELAY),
            DamagePoll {
                dirty: true,
                settling: false,
            }
        );

        // 4. Continuous map/unmap storm is strictly bounded by MAP_SETTLE_MAX_DEFER (no starvation).
        let t3 = t2 + Duration::from_millis(50);
        assert_eq!(
            gate.poll(true, true, t3),
            DamagePoll {
                dirty: false,
                settling: true,
            }
        );
        for ms in (4..32).step_by(4) {
            let res = gate.poll(true, true, t3 + Duration::from_millis(ms));
            assert_eq!(
                res,
                DamagePoll {
                    dirty: false,
                    settling: true,
                }
            );
        }
        assert_eq!(
            gate.poll(false, true, t3 + MAP_SETTLE_MAX_DEFER),
            DamagePoll {
                dirty: true,
                settling: false,
            }
        );
    }

    #[test]
    fn map_settle_gate_randomized_invariants() {
        let mut seed: u64 = 0xfeed_face_cafe_1234;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut now = Instant::now();
        let mut gate = MapSettleGate::new();
        let mut oracle_dirty = false;
        let mut first_deferred_dirty: Option<Instant> = None;

        for step in 0..2000 {
            let dt = match next() % 5 {
                0 => 1,
                1 => 4,
                2 => 8,
                3 => 16,
                _ => 40,
            };
            now += Duration::from_millis(dt);
            let damaged = (next() % 3) == 0;
            let map_or_unmap = (next() % 5) == 0;
            if damaged {
                oracle_dirty = true;
                first_deferred_dirty.get_or_insert(now);
            }
            let out = gate.poll(damaged, map_or_unmap, now);
            assert!(
                !(out.dirty && out.settling),
                "step {step}: cannot be simultaneously dirty and settling"
            );
            if out.dirty {
                assert!(
                    oracle_dirty,
                    "step {step}: emitted dirty without any region damage"
                );
                oracle_dirty = false;
                first_deferred_dirty = None;
            } else if oracle_dirty && !out.settling {
                panic!("step {step}: lost pending dirty event while not settling");
            } else if let Some(since) = first_deferred_dirty {
                assert!(
                    now.saturating_duration_since(since) < MAP_SETTLE_MAX_DEFER,
                    "step {step}: dirty event deferred longer than MAP_SETTLE_MAX_DEFER"
                );
            }
        }
    }

    #[test]
    fn lock_screen_detection_and_grabbed_input_delivery_on_xvfb() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping live lock-screen test");
            return;
        };
        let locker = Display::open_named(Some(&xvfb.display)).unwrap();
        let screen_w = unsafe { (locker.x.XDisplayWidth)(locker.raw, locker.screen) as u32 };
        let screen_h = unsafe { (locker.x.XDisplayHeight)(locker.raw, locker.screen) as u32 };
        // Fullscreen locker window named "i3lock" holding active keyboard + pointer grabs.
        let lock_win = create_test_window(&locker, 0, 0, screen_w, screen_h, "i3lock");
        locker.grab_window_input(lock_win).unwrap();

        let layout = locker.select(&Selection::Layout).unwrap();
        assert_eq!(layout.len(), 1);
        let status = locker.inspect_selection_status(&Selection::Layout, &layout);
        assert_eq!(
            status,
            StreamStatus::ScreenLocked {
                locker: "i3lock".into(),
            }
        );

        let mut sink = InputSink::new_on_display(Some(&xvfb.display), false, false).unwrap();
        sink.set_stream_status(&status);

        // Drain any pre-existing events on the locker connection.
        unsafe {
            (locker.x.XSync)(locker.raw, 0);
            while (locker.x.XPending)(locker.raw) > 0 {
                let mut e: xlib::XEvent = std::mem::zeroed();
                (locker.x.XNextEvent)(locker.raw, &mut e);
            }
        }

        // Inject a password character ('p') and Return through InputSink into the grabbed locker.
        let source_id = layout[0].id;
        for &sym in &[b'p' as u64, 0xff0du64] {
            sink.apply(
                &Input::Key {
                    source: source_id,
                    keysym: sym,
                    down: true,
                },
                &layout,
            );
            sink.apply(
                &Input::Key {
                    source: source_id,
                    keysym: sym,
                    down: false,
                },
                &layout,
            );
        }
        let mut received_syms = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while received_syms.len() < 2 && Instant::now() < deadline {
            unsafe {
                (locker.x.XSync)(locker.raw, 0);
                while (locker.x.XPending)(locker.raw) > 0 {
                    let mut e: xlib::XEvent = std::mem::zeroed();
                    (locker.x.XNextEvent)(locker.raw, &mut e);
                    if e.get_type() == xlib::KeyPress {
                        received_syms.push((locker.x.XLookupKeysym)(&mut e.key, 0));
                    }
                }
            }
            if received_syms.len() < 2 {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        locker.ungrab_window_input();
        assert_eq!(
            received_syms,
            vec![b'p' as u64, 0xff0du64],
            "grabbed X11 screen locker must receive injected unlock keystrokes"
        );
    }

    #[test]
    fn concurrent_libxext_and_libxi_lifecycle_does_not_corrupt_heap() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping concurrent libXext/libXi stress test");
            return;
        };
        let mut threads = Vec::new();
        for worker in 0..4 {
            let disp = xvfb.display.clone();
            threads.push(std::thread::spawn(move || {
                let xt = xtest::Xf86vmode::open().unwrap();
                for i in 0..60 {
                    let d = Display::open_named(Some(&disp)).unwrap();
                    match (worker + i) % 3 {
                        0 => {
                            let names = list_mpx_master_names(&d);
                            assert!(!names.is_empty());
                        }
                        1 => unsafe {
                            let _xext = lock_xext();
                            (xt.XTestFakeMotionEvent)(d.raw, d.screen, 10, 10, 0);
                        },
                        _ => {
                            let _ = crate::cursor::CursorTracker::open_named(Some(&disp));
                        }
                    }
                    drop(d);
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
    }

    #[test]
    fn xrr_mode_refresh_hz_computes_standard_interlaced_and_doublescan_rates() {
        // 3840x2160 @ 60.00 Hz (533.25 MHz / (4000 * 2222) = 59.997 Hz)
        assert_eq!(xrr_mode_refresh_hz(533_250_000, 4000, 2222, 0), Some(60));
        // 1920x1080 @ 144.00 Hz (325.08 MHz / (2080 * 1085) = 144.04 Hz)
        assert_eq!(xrr_mode_refresh_hz(325_080_000, 2080, 1085, 0), Some(144));
        // 1920x1080 @ 59.94 Hz
        assert_eq!(xrr_mode_refresh_hz(148_350_000, 2200, 1125, 0), Some(60));
        // Interlaced (0x10) halves effective vTotal -> doubles field rate.
        assert_eq!(xrr_mode_refresh_hz(74_250_000, 2200, 1125, 0x10), Some(60));
        // DoubleScan (0x20) doubles effective vTotal -> halves rate.
        assert_eq!(xrr_mode_refresh_hz(148_500_000, 2200, 1125, 0x20), Some(30));
        // Zero/invalid timings return None.
        assert_eq!(xrr_mode_refresh_hz(0, 2200, 1125, 0), None);
        assert_eq!(xrr_mode_refresh_hz(148_500_000, 0, 1125, 0), None);
        assert_eq!(xrr_mode_refresh_hz(148_500_000, 2200, 0, 0), None);
    }

    #[test]
    fn xi2_touch_selects_hierarchy_on_root_and_cleanly_configures_window_on_xvfb() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping XI2 touch selection integration test");
            return;
        };
        let display = Display::open_named(Some(&xvfb.display)).unwrap();
        let window = unsafe {
            let win = (display.x.XCreateSimpleWindow)(
                display.raw,
                display.root(),
                0,
                0,
                320,
                240,
                0,
                0,
                0,
            );
            (display.x.XMapWindow)(display.raw, win);
            (display.x.XSync)(display.raw, 0);
            win
        };
        let xi = Xi2TouchState::open(&display, window)
            .expect("Xvfb with XInput 2.2 should initialize Xi2TouchState");
        unsafe {
            let _xext = lock_xext();
            (display.x.XSync)(display.raw, 0);
            let mut n = 0;
            let masks = (xi.xi2.XIGetSelectedEvents)(display.raw, display.root(), &mut n);
            assert!(!masks.is_null() && n > 0, "root must have XI2 hierarchy mask selected");
            let slice = std::slice::from_raw_parts(masks, n as usize);
            let has_hier = slice.iter().any(|m| {
                m.deviceid == xinput2::XIAllDevices
                    && m.mask_len > (xinput2::XI_HierarchyChanged >> 3)
                    && ((*m.mask.add((xinput2::XI_HierarchyChanged >> 3) as usize))
                        & (1 << (xinput2::XI_HierarchyChanged & 7)))
                        != 0
            });
            (display.x.XFree)(masks.cast());
            assert!(
                has_hier,
                "XI_HierarchyChanged must be selected on the root window (XIAllDevices)"
            );
            (display.x.XDestroyWindow)(display.raw, window);
        }
    }

    /// Real libX11 + Xvfb regression test proving `XNextEvent` + `XGetEventData` inline preserves
    /// EVERY `XGenericEventCookie` in a multi-event batch (the exact bug that broke 2-finger
    /// pinch-to-zoom when `events()` batched `XNextEvent` calls before `XGetEventData`).
    #[test]
    fn e2e_x11_batched_generic_event_cookies_all_survive_inline_drain_on_xvfb() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping GenericEvent cookie batch test");
            return;
        };
        let display = Display::open_named(Some(&xvfb.display)).unwrap();
        let xi2 = xinput2::XInput2::open().unwrap();
        let mut opcode = 0;
        let mut ev_base = 0;
        let mut err_base = 0;
        let mut major = 2;
        let mut minor = 2;
        unsafe {
            assert_ne!(
                (display.x.XQueryExtension)(
                    display.raw,
                    c"XInputExtension".as_ptr(),
                    &mut opcode,
                    &mut ev_base,
                    &mut err_base,
                ),
                0
            );
            let _xext = lock_xext();
            assert_eq!((xi2.XIQueryVersion)(display.raw, &mut major, &mut minor), 0);
            let win = (display.x.XCreateSimpleWindow)(
                display.raw,
                display.root(),
                0,
                0,
                400,
                300,
                0,
                0,
                0,
            );
            (display.x.XMapWindow)(display.raw, win);
            let mut mask_bits = [0u8; 4];
            let mbit = xinput2::XI_Motion as usize;
            mask_bits[mbit >> 3] |= 1 << (mbit & 7);
            let mut mask = xinput2::XIEventMask {
                deviceid: xinput2::XIAllMasterDevices,
                mask_len: mask_bits.len() as i32,
                mask: mask_bits.as_mut_ptr(),
            };
            (xi2.XISelectEvents)(display.raw, win, &mut mask, 1);
            (display.x.XSync)(display.raw, 0);

            // Inject 4 consecutive XI_Motion events so 4 GenericEvent cookies sit in the queue at once.
            let xt = xtest::Xf86vmode::open().unwrap();
            for step in 0..4 {
                (xt.XTestFakeMotionEvent)(display.raw, display.screen, 50 + step * 30, 60 + step * 20, 0);
            }
            (display.x.XSync)(display.raw, 0);

            // Inline XNextEvent -> XGetEventData -> XFreeEventData (GlWindow::window_events pattern).
            let mut decoded = 0usize;
            while (display.x.XPending)(display.raw) > 0 {
                let mut e: xlib::XEvent = std::mem::zeroed();
                (display.x.XNextEvent)(display.raw, &mut e);
                if e.get_type() == xlib::GenericEvent {
                    let mut cookie = e.generic_event_cookie;
                    if cookie.extension == opcode
                        && (display.x.XGetEventData)(display.raw, &mut cookie) != 0
                    {
                        if cookie.evtype == xinput2::XI_Motion && !cookie.data.is_null() {
                            decoded += 1;
                        }
                        (display.x.XFreeEventData)(display.raw, &mut cookie);
                    }
                }
            }
            (display.x.XDestroyWindow)(display.raw, win);
            assert!(
                decoded >= 4,
                "inline XNextEvent+XGetEventData must preserve all 4 batched XI2 GenericEvent cookies, got {decoded}"
            );
        }
    }

    /// Real X11 (`Xvfb`) end-to-end test verifying `hotkeys::synthetic_key_sequence` (used by the
    /// Send Reserved Key submenu) delivers reserved chords (`Ctrl+Alt+Shift+/` and
    /// `Ctrl+Alt+Shift+F5`) to the focused remote X11 window with exact modifiers and leaves no
    /// stuck keys afterwards.
    #[test]
    fn e2e_send_reserved_key_sequence_delivers_chord_with_modifiers_on_xvfb() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping send-reserved-key X11 e2e test");
            return;
        };
        let target_disp = Display::open_named(Some(&xvfb.display)).unwrap();
        let win = create_test_window(&target_disp, 20, 20, 400, 300, "reserved-key-target");
        unsafe {
            (target_disp.x.XSetInputFocus)(
                target_disp.raw,
                win,
                xlib::RevertToPointerRoot,
                xlib::CurrentTime,
            );
            (target_disp.x.XSync)(target_disp.raw, 0);
            while (target_disp.x.XPending)(target_disp.raw) > 0 {
                let mut e: xlib::XEvent = std::mem::zeroed();
                (target_disp.x.XNextEvent)(target_disp.raw, &mut e);
            }
        }

        let sources = target_disp.select(&Selection::Layout).unwrap();
        let source_id = sources[0].id;
        let mut sink = InputSink::new_on_display(Some(&xvfb.display), false, false).unwrap();

        let cfg = crate::hotkeys::HotkeyConfig::default();
        let slash = &cfg.filtered_reserved_key_bindings("slash")[0];
        let f5 = &cfg.filtered_reserved_key_bindings("f5")[0];
        for binding in [slash, f5] {
            for ev in crate::hotkeys::synthetic_key_sequence(source_id, &binding.keysyms) {
                sink.apply(&ev, &sources);
            }
        }
        let want_mods = xlib::ControlMask | xlib::Mod1Mask | xlib::ShiftMask;
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !(seen.contains(&(0x2f, want_mods)) && seen.contains(&(0xffc2, want_mods)))
            && Instant::now() < deadline
        {
            unsafe {
                (target_disp.x.XSync)(target_disp.raw, 0);
                while (target_disp.x.XPending)(target_disp.raw) > 0 {
                    let mut e: xlib::XEvent = std::mem::zeroed();
                    (target_disp.x.XNextEvent)(target_disp.raw, &mut e);
                    if e.get_type() == xlib::KeyPress {
                        let sym = (target_disp.x.XLookupKeysym)(&mut e.key, 0);
                        seen.push((sym, e.key.state & want_mods));
                    }
                }
            }
            if !(seen.contains(&(0x2f, want_mods)) && seen.contains(&(0xffc2, want_mods))) {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(
            seen.contains(&(0x2f, want_mods)),
            "expected Ctrl+Alt+Shift+/ KeyPress on remote X11 window, got {seen:?}"
        );
        assert!(
            seen.contains(&(0xffc2, want_mods)),
            "expected Ctrl+Alt+Shift+F5 KeyPress on remote X11 window, got {seen:?}"
        );
        // Verify no modifier or key remains stuck down in InputSink.
        assert!(sink.keys.is_empty(), "stuck keys remained after synthetic chord: {:?}", sink.keys);
    }

    #[test]
    fn lock_screen_with_app_and_window_handoff_and_unlock_input_on_xvfb() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping app/window lock-screen Xvfb test");
            return;
        };
        let disp = Display::open_named(Some(&xvfb.display)).unwrap();
        let screen_w = unsafe { (disp.x.XDisplayWidth)(disp.raw, disp.screen) as u32 };
        let screen_h = unsafe { (disp.x.XDisplayHeight)(disp.raw, disp.screen) as u32 };

        // 1. Visible target application window.
        let app_win = create_test_window(&disp, 80, 60, 420, 320, "TargetApp");
        let (_, eff, st) = disp
            .resolve_selection(&Selection::App("TargetApp".into()))
            .unwrap();
        assert_eq!(eff.len(), 1);
        assert_eq!(eff[0].id, app_win);
        assert_eq!(eff[0].kind, "window");
        assert_eq!(st, StreamStatus::Active);

        let (_, win_eff, win_st) = disp.resolve_selection(&Selection::Window(app_win)).unwrap();
        assert_eq!(win_eff.len(), 1);
        assert_eq!(win_eff[0].id, app_win);
        assert_eq!(win_st, StreamStatus::Active);

        // 2. Activate fullscreen X11 screen locker holding keyboard + pointer grabs.
        let lock_disp = Display::open_named(Some(&xvfb.display)).unwrap();
        let lock_win = create_test_window(&lock_disp, 0, 0, screen_w, screen_h, "i3lock");
        lock_disp.grab_window_input(lock_win).unwrap();

        // Screen locker must NEVER appear as a regular window or open app in `sources()`.
        let all_while_locked = disp.sources().unwrap();
        assert!(
            !all_while_locked.iter().any(|s| s.id == lock_win),
            "screen locker must be excluded from selectable window sources"
        );
        assert!(
            !crate::protocol::extract_open_apps(&all_while_locked)
                .iter()
                .any(|a| a.eq_ignore_ascii_case("i3lock")),
            "screen locker must not appear in open apps list"
        );

        // Both --app and --window must hand off to the display source (no app leak) and report ScreenLocked!
        let (_, app_locked_eff, app_locked_st) = disp
            .resolve_selection(&Selection::App("TargetApp".into()))
            .unwrap();
        assert_eq!(
            app_locked_st,
            StreamStatus::ScreenLocked {
                locker: "i3lock".into()
            }
        );
        assert_eq!(app_locked_eff.len(), 1);
        assert_ne!(app_locked_eff[0].kind, "window", "must not leak app window while locked");

        let (_, win_locked_eff, win_locked_st) =
            disp.resolve_selection(&Selection::Window(app_win)).unwrap();
        assert_eq!(
            win_locked_st,
            StreamStatus::ScreenLocked {
                locker: "i3lock".into()
            }
        );
        assert_eq!(win_locked_eff.len(), 1);
        assert_ne!(win_locked_eff[0].kind, "window", "must not leak window while locked");

        // Even if the app window is unmapped/minimized while locked, status remains ScreenLocked
        // with a display source so the user can unlock instead of seeing a broken Restore card.
        unsafe {
            (disp.x.XUnmapWindow)(disp.raw, app_win);
            (disp.x.XSync)(disp.raw, 0);
        }
        let (_, min_locked_eff, min_locked_st) = disp
            .resolve_selection(&Selection::App("TargetApp".into()))
            .unwrap();
        assert_eq!(
            min_locked_st,
            StreamStatus::ScreenLocked {
                locker: "i3lock".into()
            }
        );
        assert_eq!(min_locked_eff.len(), 1);
        assert_ne!(min_locked_eff[0].kind, "window");

        // Re-map app window underneath the locker and verify unlock keystrokes reach the locker.
        unsafe {
            (disp.x.XMapWindow)(disp.raw, app_win);
            (disp.x.XSync)(disp.raw, 0);
            (lock_disp.x.XSync)(lock_disp.raw, 0);
            while (lock_disp.x.XPending)(lock_disp.raw) > 0 {
                let mut e: xlib::XEvent = std::mem::zeroed();
                (lock_disp.x.XNextEvent)(lock_disp.raw, &mut e);
            }
        }
        let mut sink = InputSink::new_on_display(Some(&xvfb.display), false, false).unwrap();
        sink.set_stream_status(&app_locked_st);
        let lock_src_id = app_locked_eff[0].id;
        for &sym in &[b'u' as u64, b'n' as u64, 0xff0du64] {
            sink.apply(
                &Input::Key {
                    source: lock_src_id,
                    keysym: sym,
                    down: true,
                },
                &app_locked_eff,
            );
            sink.apply(
                &Input::Key {
                    source: lock_src_id,
                    keysym: sym,
                    down: false,
                },
                &app_locked_eff,
            );
        }
        let mut got_syms = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while got_syms.len() < 3 && Instant::now() < deadline {
            unsafe {
                (lock_disp.x.XSync)(lock_disp.raw, 0);
                while (lock_disp.x.XPending)(lock_disp.raw) > 0 {
                    let mut e: xlib::XEvent = std::mem::zeroed();
                    (lock_disp.x.XNextEvent)(lock_disp.raw, &mut e);
                    if e.get_type() == xlib::KeyPress {
                        got_syms.push((lock_disp.x.XLookupKeysym)(&mut e.key, 0));
                    }
                }
            }
            if got_syms.len() < 3 {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert_eq!(
            got_syms,
            vec![b'u' as u64, b'n' as u64, 0xff0du64],
            "unlock keystrokes from --app mode must reach the grabbed X11 screen locker"
        );

        // 3. Unlock (ungrab + destroy locker): --app and --window seamlessly snap back to TargetApp!
        lock_disp.ungrab_window_input();
        unsafe {
            (lock_disp.x.XDestroyWindow)(lock_disp.raw, lock_win);
            (lock_disp.x.XSync)(lock_disp.raw, 0);
        }
        let (_, restored_app, restored_st) = disp
            .resolve_selection(&Selection::App("TargetApp".into()))
            .unwrap();
        assert_eq!(restored_st, StreamStatus::Active);
        assert_eq!(restored_app.len(), 1);
        assert_eq!(restored_app[0].id, app_win);
    }

    #[test]
    fn window_edge_cases_minimized_hidden_offscreen_partial_odd_inputonly_on_xvfb() {
        init().unwrap();
        let Some(xvfb) = spawn_xvfb() else {
            eprintln!("Xvfb not available; skipping Xvfb window edge-case test");
            return;
        };
        let disp = Display::open_named(Some(&xvfb.display)).unwrap();

        // 1. Minimized (unmapped) window -> WindowMinimized / AppMinimized -> restore brings back Active.
        let win = create_test_window(&disp, 100, 80, 360, 260, "EdgeApp");
        unsafe {
            (disp.x.XUnmapWindow)(disp.raw, win);
            (disp.x.XSync)(disp.raw, 0);
        }
        let (_, eff, st) = disp.resolve_selection(&Selection::Window(win)).unwrap();
        assert!(eff.is_empty());
        assert!(matches!(st, StreamStatus::WindowMinimized { id, .. } if id == win));
        let (_, app_eff, app_st) = disp
            .resolve_selection(&Selection::App("EdgeApp".into()))
            .unwrap();
        assert!(app_eff.is_empty());
        assert_eq!(app_st, StreamStatus::AppMinimized { app: "EdgeApp".into() });

        disp.restore_window(win, false).unwrap();
        let (_, eff, st) = disp.resolve_selection(&Selection::Window(win)).unwrap();
        assert_eq!(eff.len(), 1);
        assert_eq!(eff[0].id, win);
        assert_eq!(st, StreamStatus::Active);

        // 2. Mapped window with EWMH _NET_WM_STATE_HIDDEN (compositing WM thumbnail mode) -> hidden.
        let hidden_atom = disp.atom("_NET_WM_STATE_HIDDEN");
        let state_atom = disp.atom("_NET_WM_STATE");
        let atom_type = disp.atom("ATOM");
        unsafe {
            let val = hidden_atom as libc::c_ulong;
            (disp.x.XChangeProperty)(
                disp.raw,
                win,
                state_atom,
                atom_type,
                32,
                xlib::PropModeReplace,
                (&val as *const libc::c_ulong).cast(),
                1,
            );
            (disp.x.XSync)(disp.raw, 0);
        }
        let (_, eff, st) = disp.resolve_selection(&Selection::Window(win)).unwrap();
        assert!(eff.is_empty(), "_NET_WM_STATE_HIDDEN window must not be streamed");
        assert!(matches!(st, StreamStatus::WindowMinimized { id, .. } if id == win));
        unsafe {
            (disp.x.XDeleteProperty)(disp.raw, win, state_atom);
            (disp.x.XSync)(disp.raw, 0);
        }

        // 3. Mapped window with ICCCM WM_STATE = IconicState (3) -> hidden.
        let wm_state_atom = disp.atom("WM_STATE");
        unsafe {
            let vals: [libc::c_ulong; 2] = [3, 0]; // IconicState
            (disp.x.XChangeProperty)(
                disp.raw,
                win,
                wm_state_atom,
                wm_state_atom,
                32,
                xlib::PropModeReplace,
                vals.as_ptr().cast(),
                2,
            );
            (disp.x.XSync)(disp.raw, 0);
        }
        let (_, eff, st) = disp.resolve_selection(&Selection::Window(win)).unwrap();
        assert!(eff.is_empty(), "IconicState window must not be streamed");
        assert!(matches!(st, StreamStatus::WindowMinimized { id, .. } if id == win));
        unsafe {
            (disp.x.XDeleteProperty)(disp.raw, win, wm_state_atom);
            (disp.x.XSync)(disp.raw, 0);
        }

        // 4. Completely off-screen window (e.g. parked at (5000, 5000) or (-10000, -10000)).
        let parked = create_test_window(&disp, -10000, -10000, 400, 300, "EdgeApp");
        // With 1 visible window + 1 parked off-screen window of the same app, ONLY the visible
        // window is selected (prevents parked helpers from blowing up viewer bounding box!).
        let (_, app_eff, app_st) = disp
            .resolve_selection(&Selection::App("EdgeApp".into()))
            .unwrap();
        assert_eq!(app_st, StreamStatus::Active);
        assert_eq!(app_eff.len(), 1);
        assert_eq!(app_eff[0].id, win);

        // When the ONLY window is moved completely off-screen, it reports WindowMinimized/AppMinimized,
        // and restore_window brings it back onto the visible screen!
        unsafe {
            (disp.x.XDestroyWindow)(disp.raw, parked);
            (disp.x.XMoveWindow)(disp.raw, win, 5000, 5000);
            (disp.x.XSync)(disp.raw, 0);
        }
        let (_, eff, st) = disp.resolve_selection(&Selection::Window(win)).unwrap();
        assert!(eff.is_empty(), "completely off-screen window must be excluded from active sources");
        assert!(matches!(st, StreamStatus::WindowMinimized { id, .. } if id == win));
        disp.restore_window(win, false).unwrap();
        let (_, eff, st) = disp.resolve_selection(&Selection::Window(win)).unwrap();
        assert_eq!(st, StreamStatus::Active);
        assert_eq!(eff.len(), 1);
        assert!(eff[0].x >= 0 && eff[0].y >= 0, "restored window must be on-screen: {:?}", eff[0]);

        // 5. Partially off-screen window (negative X) is visible and captures cleanly via XComposite.
        unsafe {
            (disp.x.XMoveResizeWindow)(disp.raw, win, -150, 40, 400, 300);
            (disp.x.XSync)(disp.raw, 0);
        }
        let (_, eff, st) = disp.resolve_selection(&Selection::Window(win)).unwrap();
        assert_eq!(st, StreamStatus::Active);
        assert_eq!(eff.len(), 1);
        assert_eq!((eff[0].x, eff[0].width, eff[0].height), (-150, 400, 300));
        {
            let mut cap = Capture::new_on_display(Some(&xvfb.display), &eff[0], None, false)
                .expect("partially off-screen XComposite capture must succeed");
            let frame = cap.frame().expect("partially off-screen frame capture must succeed");
            match frame {
                CapturedFrame::Cpu(v) => assert_eq!((v.width(), v.height()), (400, 300)),
                CapturedFrame::Gpu(_) => (),
            }
        }

        // 6. Odd-dimension window (321x241) captures cleanly with even 320x240 output frame.
        unsafe {
            (disp.x.XMoveResizeWindow)(disp.raw, win, 20, 20, 321, 241);
            (disp.x.XSync)(disp.raw, 0);
        }
        let (_, eff, st) = disp.resolve_selection(&Selection::Window(win)).unwrap();
        assert_eq!(st, StreamStatus::Active);
        assert_eq!((eff[0].width, eff[0].height), (321, 241));
        {
            let mut cap = Capture::new_on_display(Some(&xvfb.display), &eff[0], None, false)
                .expect("odd-dimension XComposite capture must succeed");
            let frame = cap.frame().expect("odd-dimension frame capture must succeed");
            match frame {
                CapturedFrame::Cpu(v) => assert_eq!((v.width(), v.height()), (320, 240)),
                CapturedFrame::Gpu(_) => (),
            }
        }

        // 7. InputOnly window must NEVER appear in sources, must NOT crash Capture::new (no null
        //    visual dereference!), and must NOT trigger false AppMinimized.
        let input_only = unsafe {
            let mut attrs: xlib::XSetWindowAttributes = std::mem::zeroed();
            let w = (disp.x.XCreateWindow)(
                disp.raw,
                disp.root(),
                10,
                10,
                200,
                200,
                0,
                0,
                xlib::InputOnly as u32,
                ptr::null_mut(),
                0,
                &mut attrs,
            );
            let cname = CString::new("OnlyInputApp").unwrap();
            let mut hint = xlib::XClassHint {
                res_name: cname.as_ptr().cast_mut(),
                res_class: cname.as_ptr().cast_mut(),
            };
            (disp.x.XSetClassHint)(disp.raw, w, &mut hint);
            (disp.x.XMapWindow)(disp.raw, w);
            (disp.x.XSync)(disp.raw, 0);
            w
        };
        let (_, io_eff, io_st) = disp
            .resolve_selection(&Selection::App("OnlyInputApp".into()))
            .unwrap();
        assert!(io_eff.is_empty());
        assert_eq!(
            io_st,
            StreamStatus::WaitingForApp {
                app: "OnlyInputApp".into()
            }
        );
        let bogus_io_src = Source {
            id: input_only,
            title: "OnlyInputApp".into(),
            app: "OnlyInputApp".into(),
            kind: "window".into(),
            x: 10,
            y: 10,
            width: 200,
            height: 200,
            parent: None,
            primary: false,
            refresh_hz: None,
        };
        assert!(
            Capture::new_on_display(Some(&xvfb.display), &bogus_io_src, None, false).is_err(),
            "Capture::new on InputOnly window must return clean Err without dereferencing null visual"
        );

        // 8. Destroyed window -> WindowClosed & clean Err from Capture::new.
        let stale_src = eff[0].clone();
        unsafe {
            (disp.x.XDestroyWindow)(disp.raw, win);
            (disp.x.XDestroyWindow)(disp.raw, input_only);
            (disp.x.XSync)(disp.raw, 0);
        }
        let (_, closed_eff, closed_st) = disp.resolve_selection(&Selection::Window(win)).unwrap();
        assert!(closed_eff.is_empty());
        assert_eq!(closed_st, StreamStatus::WindowClosed { id: win });
        assert!(
            Capture::new_on_display(Some(&xvfb.display), &stale_src, None, false).is_err(),
            "Capture::new on destroyed window must return clean Err"
        );
    }

    #[test]
    fn clamp_monitor_to_root_handles_oversized_xvfb_randr_and_normal_multimonitor() {
        // Normal side-by-side 4K monitors inside a 7680x2160 root framebuffer: unchanged.
        assert_eq!(
            Display::clamp_monitor_to_root(0, 0, 3840, 2160, 7680, 2160),
            Some((0, 0, 3840, 2160))
        );
        assert_eq!(
            Display::clamp_monitor_to_root(3840, 0, 3840, 2160, 7680, 2160),
            Some((3840, 0, 3840, 2160))
        );
        // Xvfb RandR reporting default 1280x1024 when root screen is 1280x720 or 640x480:
        assert_eq!(
            Display::clamp_monitor_to_root(0, 0, 1280, 1024, 1280, 720),
            Some((0, 0, 1280, 720))
        );
        assert_eq!(
            Display::clamp_monitor_to_root(0, 0, 1280, 1024, 640, 480),
            Some((0, 0, 640, 480))
        );
        // Out-of-bounds or degenerate monitor rectangles are discarded.
        assert_eq!(Display::clamp_monitor_to_root(1280, 0, 640, 480, 1280, 720), None);
        assert_eq!(Display::clamp_monitor_to_root(0, 0, 0, 480, 1280, 720), None);
    }
}
