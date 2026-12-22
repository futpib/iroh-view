#[cfg(unix)]
use anyhow::Result;
#[cfg(unix)]
use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};
#[cfg(unix)]
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        xproto::{
            AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, MapState,
            Rectangle, WindowClass,
        },
    },
    rust_connection::RustConnection,
};

/// Subtle slate border (#3a3d4d) drawn along the exposed outer edges of a masked viewer window
/// so the masked area reads as an intentional guard rather than a dead/blank region.
pub const MASK_BORDER_BGRA: [u8; 4] = [0x4d, 0x3d, 0x3a, 0xff];
pub const MASK_BORDER_PIXEL_24: u32 = 0x003a_3d4d;
pub const MASK_BORDER_PIXEL_32: u32 = 0xff3a_3d4d;
const MASK_BORDER_PX: u32 = 2;

#[cfg(unix)]
const REFRESH_FALLBACK_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Option<Self> {
        (width > 0 && height > 0).then_some(Self {
            x,
            y,
            width,
            height,
        })
    }

    #[inline]
    pub fn right(self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    #[inline]
    pub fn bottom(self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }

    pub fn intersect(self, other: Self) -> Option<Self> {
        let x0 = i64::from(self.x).max(i64::from(other.x));
        let y0 = i64::from(self.y).max(i64::from(other.y));
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some(Self {
            x: x0 as i32,
            y: y0 as i32,
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
        })
    }

    /// Subtract `cut` from `self`, returning up to 4 pairwise-disjoint strips covering `self \ cut`.
    pub fn subtract(self, cut: Self) -> [Option<Self>; 4] {
        let Some(hit) = self.intersect(cut) else {
            return [Some(self), None, None, None];
        };
        let mut out = [None; 4];
        let mut n = 0;
        let top_h = (i64::from(hit.y) - i64::from(self.y)) as u32;
        if top_h > 0 {
            out[n] = Some(Self {
                x: self.x,
                y: self.y,
                width: self.width,
                height: top_h,
            });
            n += 1;
        }
        let bottom_h = (self.bottom() - hit.bottom()) as u32;
        if bottom_h > 0 {
            out[n] = Some(Self {
                x: self.x,
                y: hit.bottom() as i32,
                width: self.width,
                height: bottom_h,
            });
            n += 1;
        }
        let left_w = (i64::from(hit.x) - i64::from(self.x)) as u32;
        if left_w > 0 {
            out[n] = Some(Self {
                x: self.x,
                y: hit.y,
                width: left_w,
                height: hit.height,
            });
            n += 1;
        }
        let right_w = (self.right() - hit.right()) as u32;
        if right_w > 0 {
            out[n] = Some(Self {
                x: hit.right() as i32,
                y: hit.y,
                width: right_w,
                height: hit.height,
            });
        }
        out
    }

    /// Return up to 4 perimeter border strips of thickness `thickness` along the inside edges of `self`.
    pub fn border_strips(self, thickness: u32) -> [Option<Self>; 4] {
        let t = thickness.min(self.width).min(self.height);
        if t == 0 {
            return [None; 4];
        }
        let mut out = [None; 4];
        let mut n = 0;
        // Top strip
        out[n] = Some(Self {
            x: self.x,
            y: self.y,
            width: self.width,
            height: t,
        });
        n += 1;
        // Bottom strip (avoid overlap with top)
        let rem_h = self.height.saturating_sub(t);
        let bottom_h = t.min(rem_h);
        if bottom_h > 0 {
            out[n] = Some(Self {
                x: self.x,
                y: (self.bottom() - i64::from(bottom_h)) as i32,
                width: self.width,
                height: bottom_h,
            });
            n += 1;
        }
        // Left & right middle strips between top and bottom
        let mid_h = self.height.saturating_sub(t + bottom_h);
        if mid_h > 0 {
            out[n] = Some(Self {
                x: self.x,
                y: self.y + t as i32,
                width: t,
                height: mid_h,
            });
            n += 1;
            let right_w = t.min(self.width.saturating_sub(t));
            if right_w > 0 {
                out[n] = Some(Self {
                    x: (self.right() - i64::from(right_w)) as i32,
                    y: self.y + t as i32,
                    width: right_w,
                    height: mid_h,
                });
            }
        }
        out
    }

    #[cfg(unix)]
    pub fn to_x11_rect(self) -> Option<Rectangle> {
        let x = i16::try_from(self.x).ok()?;
        let y = i16::try_from(self.y).ok()?;
        let width = u16::try_from(self.width).ok()?;
        let height = u16::try_from(self.height).ok()?;
        (width > 0 && height > 0).then_some(Rectangle {
            x,
            y,
            width,
            height,
        })
    }
}

/// Source-local fill and perimeter border rectangles describing all visibly exposed `IrohView`
/// viewer pixels inside the captured screen/layout region.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MaskRegions {
    pub fills: Vec<Rect>,
    pub borders: Vec<Rect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeKind {
    Full,
    Compact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadgePlacement {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    pub kind: BadgeKind,
}

impl MaskRegions {
    pub fn is_empty(&self) -> bool {
        self.fills.is_empty()
    }

    /// Compute centered badge placements strictly inside exposed unoccluded fill rectangles so
    /// badges never spill over opaque windows stacked above the viewer.
    pub fn badge_placements(&self, ui_scale: u32) -> Vec<BadgePlacement> {
        let s = ui_scale.clamp(1, 4);
        let (full_w, full_h) = crate::overlay::badge_full_size(s);
        let (compact_w, compact_h) = crate::overlay::badge_compact_size(s);
        let pad_full = 16 * s;
        let pad_compact = 12 * s;
        let mut out = Vec::new();
        for rect in &self.fills {
            let (kind, bw, bh) = if rect.width >= full_w + pad_full
                && rect.height >= full_h + pad_full
            {
                (BadgeKind::Full, full_w, full_h)
            } else if rect.width >= compact_w + pad_compact
                && rect.height >= compact_h + pad_compact
            {
                (BadgeKind::Compact, compact_w, compact_h)
            } else {
                continue;
            };
            let cx = rect.x + ((rect.width - bw) / 2) as i32;
            let cy = rect.y + ((rect.height - bh) / 2) as i32;
            if let (Ok(x), Ok(y), Ok(width), Ok(height)) = (
                i16::try_from(cx),
                i16::try_from(cy),
                u16::try_from(bw),
                u16::try_from(bh),
            ) {
                out.push(BadgePlacement {
                    x,
                    y,
                    width,
                    height,
                    kind,
                });
            }
        }
        out
    }
}

fn subtract_from_list(rects: &mut Vec<Rect>, cut: Rect) {
    let mut next = Vec::with_capacity(rects.len());
    for rect in rects.drain(..) {
        for piece in rect.subtract(cut).into_iter().flatten() {
            next.push(piece);
        }
    }
    *rects = next;
}

/// Given the captured root-space rectangle `capture` and a bottom-to-top list of viewable
/// top-level windows `(root_rect, is_viewer, occludes_below)`, compute the exact pairwise-disjoint
/// visible regions of `IrohView` viewer windows in source-local coordinates `(0..w, 0..h)`.
///
/// Windows stacked above a viewer with `occludes_below == true` punch holes out of the viewer mask
/// so normal windows placed on top of the viewer remain fully visible in the captured stream.
#[cfg(test)]
pub fn compute_visible_masks(
    capture: Rect,
    stack_bottom_to_top: &[(Rect, bool, bool)],
) -> MaskRegions {
    compute_visible_masks_with_scale(capture, stack_bottom_to_top, 1)
}

pub fn compute_visible_masks_with_scale(
    capture: Rect,
    stack_bottom_to_top: &[(Rect, bool, bool)],
    ui_scale: u32,
) -> MaskRegions {
    // Clip to the even encode dimensions used by Capture/Encoder.
    let clamped_capture =
        match Rect::new(capture.x, capture.y, capture.width & !1, capture.height & !1) {
            Some(r) => r,
            None => return MaskRegions::default(),
        };
    let border_px = MASK_BORDER_PX * ui_scale.clamp(1, 4);
    let mut fills: Vec<Rect> = Vec::new();
    let mut borders: Vec<Rect> = Vec::new();

    for &(window_rect, is_viewer, occludes_below) in stack_bottom_to_top {
        let Some(clipped) = window_rect.intersect(clamped_capture) else {
            continue;
        };
        if is_viewer {
            subtract_from_list(&mut fills, clipped);
            subtract_from_list(&mut borders, clipped);
            fills.push(clipped);
            // Compute border strips on the viewer's full root rect, then clip to `clamped_capture`
            // so borders only appear on true outer window edges, not on monitor-clip edges.
            for strip in window_rect
                .border_strips(border_px)
                .into_iter()
                .flatten()
            {
                if let Some(edge) = strip.intersect(clamped_capture) {
                    borders.push(edge);
                }
            }
        } else if occludes_below && !fills.is_empty() {
            subtract_from_list(&mut fills, clipped);
            subtract_from_list(&mut borders, clipped);
        }
    }

    let to_local = |r: Rect| Rect {
        x: r.x - clamped_capture.x,
        y: r.y - clamped_capture.y,
        width: r.width,
        height: r.height,
    };

    MaskRegions {
        fills: fills.into_iter().map(to_local).collect(),
        borders: borders.into_iter().map(to_local).collect(),
    }
}

/// Check whether a raw X11 `WM_CLASS` property payload (`instance\0class\0`) belongs to `IrohView`.
pub fn is_iroh_view_wm_class(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim_end_matches('\0');
    trimmed
        .split('\0')
        .next_back()
        .is_some_and(|class| class == "IrohView")
}

/// Paint `masks` into a 32-bit BGRA CPU frame buffer (`stride` bytes per row): DPI-scaled
/// diagonal slate hatching across exposed viewer areas, outer border strips, and centered
/// `MIRROR GUARD` badges.
pub fn apply_bgra_masks(
    buf: &mut [u8],
    stride: usize,
    width: u32,
    height: u32,
    masks: &MaskRegions,
    ui_scale: u32,
) {
    if masks.is_empty() {
        return;
    }
    let s = ui_scale.clamp(1, 4);
    fill_bgra_hatch_rects(buf, stride, width, height, &masks.fills, s);
    fill_bgra_rects(buf, stride, width, height, &masks.borders, MASK_BORDER_BGRA);

    static FULL_BADGES: [OnceLock<Vec<u8>>; 4] = [
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
    ];
    static COMPACT_BADGES: [OnceLock<Vec<u8>>; 4] = [
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
    ];
    let idx = (s - 1) as usize;
    for placement in masks.badge_placements(s) {
        let badge = match placement.kind {
            BadgeKind::Full => {
                FULL_BADGES[idx].get_or_init(|| crate::overlay::render_mirror_badge_full_bgra(s))
            }
            BadgeKind::Compact => COMPACT_BADGES[idx]
                .get_or_init(|| crate::overlay::render_mirror_badge_compact_bgra(s)),
        };
        crate::overlay::blit_bgra(
            buf,
            stride,
            width,
            height,
            badge,
            u32::from(placement.width),
            u32::from(placement.height),
            i32::from(placement.x),
            i32::from(placement.y),
        );
    }
}

fn fill_bgra_hatch_rects(
    buf: &mut [u8],
    stride: usize,
    width: u32,
    height: u32,
    rects: &[Rect],
    ui_scale: u32,
) {
    let max_x = width as i64;
    let max_y = height as i64;
    for rect in rects {
        let x0 = i64::from(rect.x).clamp(0, max_x) as usize;
        let y0 = i64::from(rect.y).clamp(0, max_y) as usize;
        let x1 = rect.right().clamp(0, max_x) as usize;
        let y1 = rect.bottom().clamp(0, max_y) as usize;
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        for row in y0..y1 {
            let row_base = row * stride;
            for col in x0..x1 {
                let p = row_base + col * 4;
                if p + 4 > buf.len() {
                    break;
                }
                let rgba = crate::overlay::hatch_color(col, row, ui_scale);
                buf[p] = rgba[2];
                buf[p + 1] = rgba[1];
                buf[p + 2] = rgba[0];
                buf[p + 3] = rgba[3];
            }
        }
    }
}

fn fill_bgra_rects(
    buf: &mut [u8],
    stride: usize,
    width: u32,
    height: u32,
    rects: &[Rect],
    bgra: [u8; 4],
) {
    let pixel = u32::from_ne_bytes(bgra);
    let max_x = width as i64;
    let max_y = height as i64;
    for rect in rects {
        let x0 = i64::from(rect.x).clamp(0, max_x) as usize;
        let y0 = i64::from(rect.y).clamp(0, max_y) as usize;
        let x1 = rect.right().clamp(0, max_x) as usize;
        let y1 = rect.bottom().clamp(0, max_y) as usize;
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let cols = x1 - x0;
        for row in y0..y1 {
            let start = row * stride + x0 * 4;
            let end = start + cols * 4;
            if end > buf.len() {
                break;
            }
            let slice = &mut buf[start..end];
            let (prefix, middle, suffix) = unsafe { slice.align_to_mut::<u32>() };
            if prefix.is_empty() && suffix.is_empty() {
                middle.fill(pixel);
            } else {
                for px in slice.chunks_exact_mut(4) {
                    px.copy_from_slice(&bgra);
                }
            }
        }
    }
}

/// Fill an entire BGRA video buffer with the DPI-scaled full-frame hall-of-mirrors placeholder card.
pub fn fill_bgra_placeholder(
    buf: &mut [u8],
    stride: usize,
    width: u32,
    height: u32,
    dpi_scale: f32,
) {
    crate::overlay::render_full_frame_bgra(
        buf,
        stride,
        width,
        height,
        &crate::overlay::StatusCard::mirror_guard_kms(),
        dpi_scale,
    );
}

static HOST_MIRROR_GUARD: AtomicBool = AtomicBool::new(true);

/// Configure the host-wide mirror guard default (from `[host].mirror_guard` or CLI flags).
/// Still overridden by `IROH_VIEW_MIRROR_GUARD=0|1` in the environment.
pub fn set_host_default(enabled: bool) {
    HOST_MIRROR_GUARD.store(enabled, Ordering::Relaxed);
}

/// Returns whether the hall-of-mirrors guard is enabled given the client request, host env,
/// and host config default.
pub fn is_enabled(requested: bool) -> bool {
    let host_allowed = match std::env::var("IROH_VIEW_MIRROR_GUARD").ok().as_deref() {
        Some("0") => false,
        Some(_) => true,
        None => HOST_MIRROR_GUARD.load(Ordering::Relaxed),
    };
    requested && host_allowed
}

/// Event-driven X11 tracker that maintains the exact visible mask regions of `IrohView` viewer
/// windows overlapping a captured root-window region (`--screen` or `--layout`).
///
/// Subscribes to `SubstructureNotify` on the root window so steady-state frames incur zero X11
/// round trips, while window drags, resizes, maps, unmaps, and restacking refresh immediately.
#[cfg(unix)]
pub struct X11MirrorGuard {
    conn: RustConnection,
    root: u32,
    capture: Rect,
    ui_scale: u32,
    atom_net_client_list: u32,
    atom_net_wm_window_opacity: u32,
    viewer_class_cache: HashMap<u32, bool>,
    cached: MaskRegions,
    dirty: bool,
    last_refresh: Instant,
    was_masked: bool,
}

#[cfg(unix)]
impl X11MirrorGuard {
    pub fn open(capture: Rect) -> Result<Self> {
        Self::open_display(None, capture, 1)
    }

    pub fn open_with_scale(capture: Rect, ui_scale: u32) -> Result<Self> {
        Self::open_display(None, capture, ui_scale)
    }

    pub fn open_display(
        display_name: Option<&str>,
        capture: Rect,
        ui_scale: u32,
    ) -> Result<Self> {
        let (conn, screen_num) = x11rb::connect(display_name)?;
        let root = conn.setup().roots[screen_num].root;
        let client_list_cookie = conn.intern_atom(false, b"_NET_CLIENT_LIST")?;
        let opacity_cookie = conn.intern_atom(false, b"_NET_WM_WINDOW_OPACITY")?;
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE),
        )?
        .check()?;
        let atom_net_client_list = client_list_cookie.reply()?.atom;
        let atom_net_wm_window_opacity = opacity_cookie.reply()?.atom;
        let mut guard = Self {
            conn,
            root,
            capture,
            ui_scale: ui_scale.clamp(1, 4),
            atom_net_client_list,
            atom_net_wm_window_opacity,
            viewer_class_cache: HashMap::new(),
            cached: MaskRegions::default(),
            dirty: true,
            last_refresh: Instant::now(),
            was_masked: false,
        };
        let _ = guard.refresh();
        Ok(guard)
    }

    /// Return up-to-date mask regions in source-local coordinates, refreshing immediately if any
    /// top-level window moved, resized, mapped, unmapped, reparented, or changed stacking order.
    pub fn masks(&mut self) -> &MaskRegions {
        self.drain_events();
        if self.dirty || self.last_refresh.elapsed() >= REFRESH_FALLBACK_INTERVAL {
            let _ = self.refresh();
        }
        &self.cached
    }

    /// Returns `Some(true)` on transition from unmasked -> masked, `Some(false)` on masked -> clear.
    pub fn take_transition(&mut self) -> Option<bool> {
        let now_masked = !self.cached.is_empty();
        if now_masked != self.was_masked {
            self.was_masked = now_masked;
            Some(now_masked)
        } else {
            None
        }
    }

    fn drain_events(&mut self) {
        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            match ev {
                Event::ConfigureNotify(_)
                | Event::CirculateNotify(_)
                | Event::CreateNotify(_)
                | Event::UnmapNotify(_)
                | Event::GravityNotify(_) => {
                    self.dirty = true;
                }
                Event::MapNotify(e) => {
                    self.viewer_class_cache.remove(&e.window);
                    self.dirty = true;
                }
                Event::DestroyNotify(e) => {
                    self.viewer_class_cache.remove(&e.window);
                    self.dirty = true;
                }
                Event::ReparentNotify(e) => {
                    self.viewer_class_cache.remove(&e.window);
                    self.viewer_class_cache.remove(&e.parent);
                    self.dirty = true;
                }
                Event::PropertyNotify(e) if e.atom == self.atom_net_client_list => {
                    self.dirty = true;
                }
                _ => (),
            }
        }
    }

    fn refresh(&mut self) -> Result<()> {
        self.dirty = false;
        self.last_refresh = Instant::now();

        // Pipeline root query_tree + _NET_CLIENT_LIST in a single round trip.
        let tree_cookie = self.conn.query_tree(self.root)?;
        let clients_cookie = self.conn.get_property(
            false,
            self.root,
            self.atom_net_client_list,
            AtomEnum::WINDOW,
            0,
            4096,
        )?;
        let tree = tree_cookie.reply()?;
        let clients: Vec<u32> = clients_cookie
            .reply()
            .ok()
            .and_then(|r| r.value32().map(|it| it.collect()))
            .unwrap_or_default();

        // Pipeline attributes + geometry for every direct child of root in one round trip.
        let mut attr_cookies = Vec::with_capacity(tree.children.len());
        let mut geom_cookies = Vec::with_capacity(tree.children.len());
        for &w in &tree.children {
            attr_cookies.push((w, self.conn.get_window_attributes(w)?));
            geom_cookies.push(self.conn.get_geometry(w)?);
        }

        let mut viewable: Vec<(u32, Rect)> = Vec::new();
        let mut live_ids: HashSet<u32> = HashSet::with_capacity(tree.children.len() + clients.len());
        for ((w, attr_c), geom_c) in attr_cookies.into_iter().zip(geom_cookies) {
            live_ids.insert(w);
            let (Ok(attr), Ok(geom)) = (attr_c.reply(), geom_c.reply()) else {
                continue;
            };
            if attr.map_state != MapState::VIEWABLE || attr.class == WindowClass::INPUT_ONLY {
                continue;
            }
            let bw = u32::from(geom.border_width);
            let Some(rect) = Rect::new(
                i32::from(geom.x),
                i32::from(geom.y),
                u32::from(geom.width) + 2 * bw,
                u32::from(geom.height) + 2 * bw,
            ) else {
                continue;
            };
            viewable.push((w, rect));
        }
        for &c in &clients {
            live_ids.insert(c);
        }
        self.viewer_class_cache.retain(|id, _| live_ids.contains(id));

        // Batch WM_CLASS lookups for any uncached viewable top-level windows or EWMH clients.
        let mut uncached: Vec<u32> = Vec::new();
        for &(w, _) in &viewable {
            if !self.viewer_class_cache.contains_key(&w) {
                uncached.push(w);
            }
        }
        for &c in &clients {
            if !self.viewer_class_cache.contains_key(&c) && !uncached.contains(&c) {
                uncached.push(c);
            }
        }
        if !uncached.is_empty() {
            let mut class_cookies = Vec::with_capacity(uncached.len());
            for &w in &uncached {
                class_cookies.push((
                    w,
                    self.conn.get_property(
                        false,
                        w,
                        AtomEnum::WM_CLASS,
                        AtomEnum::STRING,
                        0,
                        256,
                    )?,
                ));
            }
            for (w, cookie) in class_cookies {
                let is_viewer = cookie
                    .reply()
                    .ok()
                    .is_some_and(|r| is_iroh_view_wm_class(&r.value));
                self.viewer_class_cache.insert(w, is_viewer);
            }
        }

        // Map any EWMH `IrohView` client window up to its top-level WM frame child of root.
        let mut viewer_frames: HashSet<u32> = HashSet::new();
        for &(w, _) in &viewable {
            if self.viewer_class_cache.get(&w).copied().unwrap_or(false) {
                viewer_frames.insert(w);
            }
        }
        for &c in &clients {
            if self.viewer_class_cache.get(&c).copied().unwrap_or(false)
                && let Some(frame) = self.top_level_frame(c)
            {
                viewer_frames.insert(frame);
            }
        }

        // Fallback for non-EWMH reparenting WMs (no _NET_CLIENT_LIST): inspect shallow children
        // of viewable top-level frames that did not directly match WM_CLASS.
        if clients.is_empty() {
            for &(w, _) in &viewable {
                if !viewer_frames.contains(&w) && self.subtree_contains_viewer(w, 2) {
                    viewer_frames.insert(w);
                }
            }
        }

        if viewer_frames.is_empty() {
            self.cached.fills.clear();
            self.cached.borders.clear();
            return Ok(());
        }

        // Only query opacity for non-viewer windows stacked above the lowest viewer window so
        // translucent overlays (_NET_WM_WINDOW_OPACITY < u32::MAX) never punch holes in the mask.
        let first_viewer_idx = viewable
            .iter()
            .position(|(w, _)| viewer_frames.contains(w))
            .unwrap_or(viewable.len());
        let mut opacity_cookies = Vec::new();
        for &(w, _) in &viewable[first_viewer_idx..] {
            if !viewer_frames.contains(&w) {
                opacity_cookies.push((
                    w,
                    self.conn.get_property(
                        false,
                        w,
                        self.atom_net_wm_window_opacity,
                        AtomEnum::CARDINAL,
                        0,
                        1,
                    )?,
                ));
            }
        }
        let mut translucent: HashSet<u32> = HashSet::new();
        for (w, cookie) in opacity_cookies {
            if let Ok(reply) = cookie.reply()
                && let Some(opacity) = reply.value32().and_then(|mut it| it.next())
                && opacity < u32::MAX
            {
                translucent.insert(w);
            }
        }

        let stack: Vec<(Rect, bool, bool)> = viewable
            .into_iter()
            .map(|(w, rect)| {
                let is_viewer = viewer_frames.contains(&w);
                let occludes_below = !is_viewer && !translucent.contains(&w);
                (rect, is_viewer, occludes_below)
            })
            .collect();
        self.cached = compute_visible_masks_with_scale(self.capture, &stack, self.ui_scale);
        Ok(())
    }

    fn top_level_frame(&self, window: u32) -> Option<u32> {
        let mut current = window;
        for _ in 0..16 {
            let reply = self.conn.query_tree(current).ok()?.reply().ok()?;
            if reply.parent == self.root {
                return Some(current);
            }
            if reply.parent == 0 {
                return None;
            }
            current = reply.parent;
        }
        None
    }

    fn subtree_contains_viewer(&mut self, frame: u32, max_depth: usize) -> bool {
        let mut queue: VecDeque<(u32, usize)> = VecDeque::new();
        queue.push_back((frame, 0));
        while let Some((w, depth)) = queue.pop_front() {
            if depth > 0 {
                let is_viewer = if let Some(&cached) = self.viewer_class_cache.get(&w) {
                    cached
                } else {
                    let v = self
                        .conn
                        .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .is_some_and(|r| is_iroh_view_wm_class(&r.value));
                    self.viewer_class_cache.insert(w, v);
                    v
                };
                if is_viewer {
                    return true;
                }
            }
            if depth >= max_depth {
                continue;
            }
            if let Ok(Ok(tree)) = self.conn.query_tree(w).map(|c| c.reply()) {
                for child in tree.children {
                    queue.push_back((child, depth + 1));
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wm_class_matches_exact_iroh_view_only() {
        assert!(is_iroh_view_wm_class(b"IrohView\0IrohView\0"));
        assert!(is_iroh_view_wm_class(b"iroh-view\0IrohView\0"));
        assert!(is_iroh_view_wm_class(b"IrohView"));
        assert!(!is_iroh_view_wm_class(b"IrohViewFixture\0IrohViewFixture\0"));
        assert!(!is_iroh_view_wm_class(b"IrohViewDialogFixture\0IrohViewDialogFixture\0"));
        assert!(!is_iroh_view_wm_class(b"firefox\0Firefox\0"));
        assert!(!is_iroh_view_wm_class(b""));
    }

    #[test]
    fn masks_viewer_on_same_monitor_and_ignores_other_monitor() {
        let screen_dp1 = Rect::new(0, 0, 1920, 1080).unwrap();
        let screen_dp2 = Rect::new(1920, 0, 1920, 1080).unwrap();
        let viewer = Rect::new(100, 200, 800, 600).unwrap();

        let on_dp1 = compute_visible_masks(screen_dp1, &[(viewer, true, false)]);
        assert_eq!(on_dp1.fills, vec![viewer]);
        assert_eq!(on_dp1.borders.len(), 4);

        let on_dp2 = compute_visible_masks(screen_dp2, &[(viewer, true, false)]);
        assert!(on_dp2.is_empty());
    }

    #[test]
    fn translates_to_source_local_coords_and_clips_straddling_viewer() {
        let screen_dp2 = Rect::new(1920, 0, 1920, 1080).unwrap();
        let viewer = Rect::new(1720, 100, 600, 400).unwrap(); // 400px inside DP-2

        let masked = compute_visible_masks(screen_dp2, &[(viewer, true, false)]);
        assert_eq!(masked.fills, vec![Rect::new(0, 100, 400, 400).unwrap()]);
        // Left edge of the viewer is off-screen on DP-1, so only top/bottom/right borders appear.
        assert_eq!(masked.borders.len(), 3);
        assert!(masked.borders.iter().all(|b| b.x >= 0 && b.right() <= 400));
    }

    #[test]
    fn opaque_window_above_viewer_unoccludes_overlap_while_translucent_does_not() {
        let screen = Rect::new(0, 0, 1920, 1080).unwrap();
        let viewer = Rect::new(100, 100, 400, 300).unwrap();
        let terminal_above = Rect::new(200, 150, 200, 200).unwrap();

        let masked = compute_visible_masks(
            screen,
            &[(viewer, true, false), (terminal_above, false, true)],
        );
        // Remaining visible area of viewer = 400*300 - 200*200 = 80_000 px^2.
        let area: u64 = masked
            .fills
            .iter()
            .map(|r| u64::from(r.width) * u64::from(r.height))
            .sum();
        assert_eq!(area, 400 * 300 - 200 * 200);
        // None of the mask rects may intersect the opaque terminal stacked above the viewer.
        for r in masked.fills.iter().chain(&masked.borders) {
            assert!(r.intersect(terminal_above).is_none(), "mask hit terminal: {r:?}");
        }

        // A translucent overlay above the viewer must NOT punch a hole in the mask.
        let masked_translucent = compute_visible_masks(
            screen,
            &[(viewer, true, false), (terminal_above, false, false)],
        );
        assert_eq!(masked_translucent.fills, vec![viewer]);
    }

    #[test]
    fn fullscreen_window_above_viewer_clears_mask_completely() {
        let screen = Rect::new(0, 0, 1920, 1080).unwrap();
        let viewer = Rect::new(100, 100, 400, 300).unwrap();
        let masked = compute_visible_masks(
            screen,
            &[(viewer, true, false), (screen, false, true)],
        );
        assert!(masked.is_empty());
    }

    #[test]
    fn multiple_overlapping_viewers_produce_disjoint_mask_rects() {
        let screen = Rect::new(0, 0, 1920, 1080).unwrap();
        let v1 = Rect::new(100, 100, 300, 300).unwrap();
        let v2 = Rect::new(250, 200, 300, 300).unwrap();
        let masked = compute_visible_masks(screen, &[(v1, true, false), (v2, true, false)]);
        for (i, a) in masked.fills.iter().enumerate() {
            for b in &masked.fills[i + 1..] {
                assert!(a.intersect(*b).is_none(), "overlapping fills: {a:?} & {b:?}");
            }
        }
        let area: u64 = masked
            .fills
            .iter()
            .map(|r| u64::from(r.width) * u64::from(r.height))
            .sum();
        // Union of two 300x300 squares overlapping by 150x200.
        assert_eq!(area, 300 * 300 + 300 * 300 - 150 * 200);
    }

    #[test]
    fn apply_bgra_masks_paints_fill_and_border_only_inside_region() {
        let (w, h) = (64u32, 64u32);
        let stride = (w * 4) as usize;
        let mut buf = vec![0xaa_u8; stride * h as usize];
        let rect = Rect::new(10, 12, 20, 16).unwrap();
        let masks = compute_visible_masks(Rect::new(0, 0, w, h).unwrap(), &[(rect, true, false)]);

        apply_bgra_masks(&mut buf, stride, w, h, &masks, 1);

        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let p = y * stride + x * 4;
            [buf[p], buf[p + 1], buf[p + 2], buf[p + 3]]
        };
        // Outside untouched
        assert_eq!(pixel(9, 12), [0xaa; 4]);
        assert_eq!(pixel(30, 12), [0xaa; 4]);
        // Border on outer edge
        assert_eq!(pixel(10, 12), MASK_BORDER_BGRA);
        assert_eq!(pixel(29, 27), MASK_BORDER_BGRA);
        // Interior fill uses diagonal hatch color at (20, 20)
        let hatch = crate::overlay::hatch_color(20, 20, 1);
        assert_eq!(pixel(20, 20), [hatch[2], hatch[1], hatch[0], hatch[3]]);
    }

    #[cfg(unix)]
    #[test]
    fn hidpi_xft_dpi_parsing_and_scaled_mask_badges() {
        assert_eq!(
            crate::x11::parse_xft_dpi("! comment\nXft.dpi:\t192\nXcursor.size: 48\n"),
            Some(192.0)
        );
        assert_eq!(crate::x11::parse_xft_dpi("xft.dpi: 144.5"), Some(144.5));
        assert_eq!(crate::x11::parse_xft_dpi("*dpi: 288"), Some(288.0));
        assert_eq!(crate::x11::parse_xft_dpi("Xft.dpi: bogus"), None);
        assert_eq!(crate::x11::parse_xft_dpi(""), None);

        // At 2x HiDPI, a 4K viewer (800x400) gets a 640x192 full badge and 4px outer border.
        let screen = Rect::new(0, 0, 3840, 2160).unwrap();
        let viewer = Rect::new(200, 200, 800, 400).unwrap();
        let masked_2x = compute_visible_masks_with_scale(screen, &[(viewer, true, false)], 2);
        assert_eq!(masked_2x.borders[0].height, 4);
        let badges = masked_2x.badge_placements(2);
        assert_eq!(badges.len(), 1);
        assert_eq!(badges[0].kind, BadgeKind::Full);
        assert_eq!((badges[0].width, badges[0].height), (640, 192));
    }

    #[cfg(unix)]
    #[test]
    fn live_xvfb_masks_viewer_respects_z_order_tracks_moves_and_reparenting() {
        use std::process::{Child, Command, Stdio};
        use x11rb::protocol::xproto::{
            ConfigureWindowAux, CreateGCAux, CreateWindowAux, FillStyle, ImageFormat, PropMode,
            SubwindowMode,
        };
        use x11rb::wrapper::ConnectionExt as _;

        if Command::new("Xvfb")
            .arg("-help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            eprintln!("skipping live Xvfb mirror-guard test: Xvfb not installed");
            return;
        }

        use std::io::{BufRead, BufReader};
        use std::os::fd::FromRawFd;
        use std::os::unix::process::CommandExt;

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

        // Let Xvfb pick an unused display atomically via `-displayfd` so parallel tests never
        // collide on fixed display numbers or leak lock/socket files.
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return;
        }
        let read_fd = fds[0];
        let write_fd = fds[1];
        let mut cmd = Command::new("Xvfb");
        cmd.args([
            "-noreset",
            "-screen",
            "0",
            "640x480x24",
            "-nolisten",
            "tcp",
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
            eprintln!("Xvfb not available; skipping live mirror_guard test");
            return;
        };
        let mut reader = BufReader::new(unsafe { std::fs::File::from_raw_fd(read_fd) });
        let mut num_buf = String::new();
        let _ = reader.read_line(&mut num_buf);
        let num = num_buf.trim();
        if num.is_empty() {
            let _ = child.kill();
            let _ = child.wait();
            eprintln!("Xvfb failed to report display; skipping live mirror_guard test");
            return;
        }
        let disp = format!(":{num}");
        let _xvfb = XvfbGuard {
            child,
            display: disp.clone(),
        };
        let (conn, screen_num) = x11rb::connect(Some(&disp)).expect("connect to Xvfb");
        let root = conn.setup().roots[screen_num].root;
        let depth = conn.setup().roots[screen_num].root_depth;

        let create_solid_win = |parent: u32, x: i16, y: i16, w: u16, h: u16, pixel: u32| -> u32 {
            let win = conn.generate_id().unwrap();
            conn.create_window(
                depth,
                win,
                parent,
                x,
                y,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().background_pixel(pixel),
            )
            .unwrap()
            .check()
            .unwrap();
            win
        };

        // Bottom: red desktop app covering the whole 640x480 display.
        let bg = create_solid_win(root, 0, 0, 640, 480, 0x00ff_0000);
        // Middle: bright green IrohView viewer window at (100, 80, 200x150).
        let viewer = create_solid_win(root, 100, 80, 200, 150, 0x0000_ff00);
        conn.change_property8(
            PropMode::REPLACE,
            viewer,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"IrohView\0IrohView\0",
        )
        .unwrap()
        .check()
        .unwrap();
        // Top: bright blue opaque window at (220, 130, 140x120) partially covering the viewer.
        let top_app = create_solid_win(root, 220, 130, 140, 120, 0x0000_00ff);

        conn.map_window(bg).unwrap().check().unwrap();
        conn.map_window(viewer).unwrap().check().unwrap();
        conn.map_window(top_app).unwrap().check().unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();

        let capture_rect = Rect::new(0, 0, 640, 480).unwrap();
        let mut guard = X11MirrorGuard::open_display(Some(&disp), capture_rect, 1).unwrap();
        let masks = guard.masks().clone();
        assert!(!masks.is_empty(), "viewer window should be masked");
        assert_eq!(guard.take_transition(), Some(true));

        // 1) Verify CPU BGRA masking on real Xvfb root pixels.
        let raw = conn
            .get_image(ImageFormat::Z_PIXMAP, root, 0, 0, 640, 480, !0)
            .unwrap()
            .reply()
            .unwrap();
        let mut cpu_buf = raw.data.clone();
        let stride = 640 * 4;
        apply_bgra_masks(&mut cpu_buf, stride, 640, 480, &masks, 1);

        let rgb_at = |buf: &[u8], x: usize, y: usize| -> [u8; 3] {
            let p = y * stride + x * 4;
            [buf[p + 2], buf[p + 1], buf[p]]
        };
        // Red background untouched
        assert_eq!(rgb_at(&cpu_buf, 20, 20), [0xff, 0x00, 0x00]);
        // Viewer outer border & interior masked (diagonal hatch, NOT green!)
        assert_eq!(rgb_at(&cpu_buf, 100, 80), [0x3a, 0x3d, 0x4d]);
        let expected_hatch = crate::overlay::hatch_color(150, 150, 1);
        assert_eq!(
            rgb_at(&cpu_buf, 150, 150),
            [expected_hatch[0], expected_hatch[1], expected_hatch[2]]
        );
        // Blue window stacked ABOVE viewer stays bright blue!
        assert_eq!(rgb_at(&cpu_buf, 250, 160), [0x00, 0x00, 0xff]);

        // 2) Verify GPU-style X11 pixmap tiled hatch + border + CopyArea badge matches CPU masking.
        let pixmap = conn.generate_id().unwrap();
        conn.create_pixmap(depth, pixmap, root, 640, 480)
            .unwrap()
            .check()
            .unwrap();
        let copy_gc = conn.generate_id().unwrap();
        conn.create_gc(
            copy_gc,
            pixmap,
            &CreateGCAux::new()
                .graphics_exposures(0)
                .subwindow_mode(SubwindowMode::INCLUDE_INFERIORS),
        )
        .unwrap()
        .check()
        .unwrap();
        let tile = conn.generate_id().unwrap();
        conn.create_pixmap(
            depth,
            tile,
            root,
            crate::overlay::HATCH_TILE_SIZE as u16,
            crate::overlay::HATCH_TILE_SIZE as u16,
        )
        .unwrap()
        .check()
        .unwrap();
        let upload_gc = conn.generate_id().unwrap();
        conn.create_gc(upload_gc, tile, &CreateGCAux::new().graphics_exposures(0))
            .unwrap()
            .check()
            .unwrap();
        conn.put_image(
            ImageFormat::Z_PIXMAP,
            tile,
            upload_gc,
            crate::overlay::HATCH_TILE_SIZE as u16,
            crate::overlay::HATCH_TILE_SIZE as u16,
            0,
            0,
            0,
            depth,
            &crate::overlay::render_hatch_tile_bgra(1),
        )
        .unwrap()
        .check()
        .unwrap();
        let mask_gc = conn.generate_id().unwrap();
        conn.create_gc(
            mask_gc,
            pixmap,
            &CreateGCAux::new()
                .graphics_exposures(0)
                .fill_style(FillStyle::TILED)
                .tile(tile),
        )
        .unwrap()
        .check()
        .unwrap();
        let border_gc = conn.generate_id().unwrap();
        conn.create_gc(
            border_gc,
            pixmap,
            &CreateGCAux::new()
                .graphics_exposures(0)
                .foreground(MASK_BORDER_PIXEL_24),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.copy_area(root, pixmap, copy_gc, 0, 0, 0, 0, 640, 480)
            .unwrap()
            .check()
            .unwrap();
        let fill_rects: Vec<_> = masks.fills.iter().filter_map(|r| r.to_x11_rect()).collect();
        let border_rects: Vec<_> = masks
            .borders
            .iter()
            .filter_map(|r| r.to_x11_rect())
            .collect();
        conn.poly_fill_rectangle(pixmap, mask_gc, &fill_rects)
            .unwrap()
            .check()
            .unwrap();
        conn.poly_fill_rectangle(pixmap, border_gc, &border_rects)
            .unwrap()
            .check()
            .unwrap();
        let gpu_img = conn
            .get_image(ImageFormat::Z_PIXMAP, pixmap, 0, 0, 640, 480, !0)
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(rgb_at(&gpu_img.data, 20, 20), [0xff, 0x00, 0x00]);
        assert_eq!(rgb_at(&gpu_img.data, 100, 80), [0x3a, 0x3d, 0x4d]);
        assert_eq!(
            rgb_at(&gpu_img.data, 150, 150),
            [expected_hatch[0], expected_hatch[1], expected_hatch[2]]
        );
        assert_eq!(rgb_at(&gpu_img.data, 250, 160), [0x00, 0x00, 0xff]);

        // 3) Move viewer dynamically — SubstructureNotify must refresh immediately without sleeping.
        conn.configure_window(viewer, &ConfigureWindowAux::new().x(380).y(260))
            .unwrap()
            .check()
            .unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        let moved = guard.masks().clone();
        assert_eq!(moved.fills, vec![Rect::new(380, 260, 200, 150).unwrap()]);
        // Unoccluded 200x150 viewer qualifies for a centered compact MIRROR GUARD badge!
        let badges = moved.badge_placements(1);
        assert_eq!(badges.len(), 1);
        assert_eq!(badges[0].kind, BadgeKind::Compact);
        let mut badge_buf = raw.data.clone();
        apply_bgra_masks(&mut badge_buf, stride, 640, 480, &moved, 1);
        let has_badge_text = (260..410usize).any(|y| {
            (380..580usize).any(|x| rgb_at(&badge_buf, x, y) == [0xec, 0xee, 0xf5])
        });
        assert!(has_badge_text, "MIRROR GUARD badge text was not painted");

        // 4) Reparented WM frame (no WM_CLASS on frame, child has WM_CLASS=IrohView).
        conn.unmap_window(viewer).unwrap().check().unwrap();
        let wm_frame = create_solid_win(root, 20, 260, 180, 120, 0x0022_2222);
        let child_viewer = create_solid_win(wm_frame, 4, 20, 172, 96, 0x0000_ff00);
        conn.change_property8(
            PropMode::REPLACE,
            child_viewer,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"IrohView\0IrohView\0",
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(child_viewer).unwrap().check().unwrap();
        conn.map_window(wm_frame).unwrap().check().unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();

        let reparented = guard.masks().clone();
        assert_eq!(
            reparented.fills,
            vec![Rect::new(20, 260, 180, 120).unwrap()],
            "non-EWMH reparented WM frame must be masked"
        );

        // Also test EWMH _NET_CLIENT_LIST parent-walk path.
        let net_client_list = conn
            .intern_atom(false, b"_NET_CLIENT_LIST")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            net_client_list,
            AtomEnum::WINDOW,
            &[bg, top_app, child_viewer],
        )
        .unwrap()
        .check()
        .unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        let ewmh = guard.masks().clone();
        assert_eq!(
            ewmh.fills,
            vec![Rect::new(20, 260, 180, 120).unwrap()],
            "EWMH reparented WM frame must be masked"
        );

        // 5) Unmapping all viewers clears the mask immediately.
        conn.unmap_window(wm_frame).unwrap().check().unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        assert!(guard.masks().is_empty());
        assert_eq!(guard.take_transition(), Some(false));

        // 6) Verify live X11 StreamStatus detection (minimized vs closed window, app minimized vs
        // waiting, disconnected monitor, and fullscreen screen locker).
        let app_win = create_solid_win(root, 40, 40, 240, 160, 0x0044_6688);
        conn.change_property8(
            PropMode::REPLACE,
            app_win,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"demo\0DemoApp\0",
        )
        .unwrap()
        .check()
        .unwrap();
        conn.change_property8(
            PropMode::REPLACE,
            app_win,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"Demo Window",
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(app_win).unwrap().check().unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();

        let xdisplay = crate::x11::Display::open_named(Some(&disp)).unwrap();
        let sel_win = crate::protocol::Selection::Window(u64::from(app_win));
        let sel_app = crate::protocol::Selection::App("DemoApp".into());

        // Mapped -> Active.
        let s = xdisplay.select(&sel_win).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(
            xdisplay.inspect_selection_status(&sel_win, &s),
            crate::protocol::StreamStatus::Active
        );

        // Unmapped (minimized/other workspace) -> WindowMinimized + AppMinimized.
        conn.unmap_window(app_win).unwrap().check().unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        let s = xdisplay.select(&sel_win).unwrap();
        assert!(s.is_empty());
        assert_eq!(
            xdisplay.inspect_selection_status(&sel_win, &s),
            crate::protocol::StreamStatus::WindowMinimized {
                id: u64::from(app_win),
                title: "Demo Window".into(),
            }
        );
        assert_eq!(
            xdisplay.inspect_selection_status(&sel_app, &[]),
            crate::protocol::StreamStatus::AppMinimized {
                app: "DemoApp".into(),
            }
        );

        // Destroyed -> WindowClosed + WaitingForApp.
        conn.destroy_window(app_win).unwrap().check().unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        assert_eq!(
            xdisplay.inspect_selection_status(&sel_win, &[]),
            crate::protocol::StreamStatus::WindowClosed {
                id: u64::from(app_win),
            }
        );
        assert_eq!(
            xdisplay.inspect_selection_status(&sel_app, &[]),
            crate::protocol::StreamStatus::WaitingForApp {
                app: "DemoApp".into(),
            }
        );

        // Disconnected screen -> ScreenUnavailable.
        assert_eq!(
            xdisplay.inspect_selection_status(
                &crate::protocol::Selection::Screen("DP-99".into()),
                &[]
            ),
            crate::protocol::StreamStatus::ScreenUnavailable {
                name: "DP-99".into(),
            }
        );

        // Fullscreen i3lock window covering layout -> ScreenLocked.
        let locker = create_solid_win(root, 0, 0, 640, 480, 0x0000_0000);
        conn.change_property8(
            PropMode::REPLACE,
            locker,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"i3lock\0i3lock\0",
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(locker).unwrap().check().unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        let layout = xdisplay.select(&crate::protocol::Selection::Layout).unwrap();
        assert_eq!(
            xdisplay.inspect_selection_status(&crate::protocol::Selection::Layout, &layout),
            crate::protocol::StreamStatus::ScreenLocked {
                locker: "i3lock".into(),
            }
        );

        // 7) Verify live X11 RESOURCE_MANAGER Xft.dpi HiDPI detection.
        conn.change_property8(
            PropMode::REPLACE,
            root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            b"Xft.dpi:\t192\n",
        )
        .unwrap()
        .check()
        .unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        let detected = xdisplay.dpi_scale_for_rect(0, 0, 640, 480);
        assert!(
            (detected - 2.0).abs() < 0.01,
            "expected 2.0x scale from Xft.dpi=192, got {detected}"
        );
    }
}
