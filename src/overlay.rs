//! Self-contained, zero-dependency status card and placeholder renderer.
//!
//! Renders crisp dark-slate cards with diagonal hatching, geometric icons, and a built-in 8x8
//! bitmap font directly into RGBA (for OpenGL viewer overlays) or BGRA (for X11 MIT-SHM, DRI3
//! GPU badge pixmaps, and DRM KMS placeholders).

use crate::protocol::StreamStatus;

/// Accent theme for a status card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accent {
    Blue,
    Amber,
    Coral,
}

impl Accent {
    const fn rgba(self) -> [u8; 4] {
        match self {
            Self::Blue => [0x5b, 0x86, 0xc5, 0xff],
            Self::Amber => [0xd4, 0x9b, 0x3b, 0xff],
            Self::Coral => [0xc9, 0x56, 0x62, 0xff],
        }
    }
}

/// Geometric icon displayed above or beside a status card title.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Mirror,
    WindowMinimized,
    WindowClosed,
    DisplayOff,
    Lock,
    Signal,
}

/// Logical description of a rendered placeholder or status card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusCard {
    pub icon: Icon,
    pub accent: Accent,
    pub title: String,
    pub subtitle: String,
    pub hint: String,
}

impl StatusCard {
    pub fn mirror_guard_kms() -> Self {
        Self {
            icon: Icon::Mirror,
            accent: Accent::Blue,
            title: "HALL OF MIRRORS GUARD".into(),
            subtitle: "KMS scanout paused while viewer overlaps this display".into(),
            hint: "Move viewer to another monitor or pass --no-mirror-guard".into(),
        }
    }

    pub fn connecting(target_label: Option<&str>) -> Self {
        Self {
            icon: Icon::Signal,
            accent: Accent::Blue,
            title: "WAITING FOR VIDEO".into(),
            subtitle: match target_label {
                Some(label) if !label.is_empty() => format!("Starting stream for {label}"),
                _ => "Waiting for first video frame from host".into(),
            },
            hint: "Streaming will begin automatically".into(),
        }
    }

    pub fn stalled(seconds: u64) -> Self {
        Self {
            icon: Icon::Signal,
            accent: Accent::Amber,
            title: "VIDEO STALLED".into(),
            subtitle: format!("No frames received for {seconds}s"),
            hint: "Waiting for next keyframe or host recovery".into(),
        }
    }

    pub fn from_status(status: &StreamStatus) -> Option<Self> {
        match status {
            StreamStatus::Active => None,
            StreamStatus::WindowMinimized { id, title } => Some(Self {
                icon: Icon::WindowMinimized,
                accent: Accent::Amber,
                title: "WINDOW MINIMIZED OR HIDDEN".into(),
                subtitle: if title.is_empty() {
                    format!("Window 0x{id:x} is not currently mapped")
                } else {
                    format!("{title} (0x{id:x})")
                },
                hint: "Restore the window or switch to its workspace to resume".into(),
            }),
            StreamStatus::WindowClosed { id } => Some(Self {
                icon: Icon::WindowClosed,
                accent: Accent::Coral,
                title: "WINDOW CLOSED".into(),
                subtitle: format!("Window 0x{id:x} no longer exists on the host"),
                hint: "Close this viewer or pick another window".into(),
            }),
            StreamStatus::AppMinimized { app } => Some(Self {
                icon: Icon::WindowMinimized,
                accent: Accent::Amber,
                title: "APPLICATION MINIMIZED".into(),
                subtitle: format!("All {app} windows are minimized or hidden"),
                hint: "Restore a window or switch to its workspace to resume".into(),
            }),
            StreamStatus::WaitingForApp { app } => Some(Self {
                icon: Icon::Signal,
                accent: Accent::Blue,
                title: "WAITING FOR APPLICATION".into(),
                subtitle: format!("No visible {app} windows on the host"),
                hint: "Open a window for this application to start streaming".into(),
            }),
            StreamStatus::ScreenUnavailable { name } => Some(Self {
                icon: Icon::DisplayOff,
                accent: Accent::Coral,
                title: "DISPLAY UNAVAILABLE".into(),
                subtitle: format!("Monitor {name} is disconnected or disabled"),
                hint: "Reconnect or enable the display to resume".into(),
            }),
            StreamStatus::ScreenLocked { locker } => Some(Self {
                icon: Icon::Lock,
                accent: Accent::Amber,
                title: "HOST SCREEN LOCKED".into(),
                subtitle: if locker.is_empty() {
                    "Host session is locked".into()
                } else {
                    format!("Screen locker active ({locker})")
                },
                hint: "Unlock the host desktop to view live video".into(),
            }),
            StreamStatus::DisplayAsleep => Some(Self {
                icon: Icon::DisplayOff,
                accent: Accent::Amber,
                title: "HOST DISPLAY ASLEEP".into(),
                subtitle: "Host monitor is in DPMS power-saving mode".into(),
                hint: "Wake the host display to resume live video".into(),
            }),
            StreamStatus::CaptureRetrying { detail } => Some(Self {
                icon: Icon::Signal,
                accent: Accent::Amber,
                title: "CAPTURE PAUSED".into(),
                subtitle: if detail.is_empty() {
                    "Source temporarily unavailable".into()
                } else {
                    detail.clone()
                },
                hint: "Retrying capture automatically...".into(),
            }),
            StreamStatus::MirrorGuardPaused => Some(Self::mirror_guard_kms()),
        }
    }
}

const BG_DARK: [u8; 4] = [0x15, 0x16, 0x1c, 0xff];
const BG_STRIPE: [u8; 4] = [0x1b, 0x1c, 0x24, 0xff];
const CARD_BG: [u8; 4] = [0x20, 0x22, 0x2c, 0xf0];
const CARD_BORDER: [u8; 4] = [0x3c, 0x40, 0x52, 0xff];
const TEXT_PRIMARY: [u8; 4] = [0xec, 0xee, 0xf5, 0xff];
const TEXT_SECONDARY: [u8; 4] = [0xb2, 0xb8, 0xc9, 0xff];
const TEXT_MUTED: [u8; 4] = [0x82, 0x89, 0x9c, 0xff];

/// Dimensions for pre-rendered host-side mirror-guard badges stamped onto GPU/CPU masked rects.
pub const BADGE_FULL_W: u32 = 320;
pub const BADGE_FULL_H: u32 = 96;
pub const BADGE_COMPACT_W: u32 = 172;
pub const BADGE_COMPACT_H: u32 = 44;

/// Dimensions for the repeating 16x16 diagonal hatch tile used on DRI3 GPU pixmaps and CPU fills.
pub const HATCH_TILE_SIZE: u32 = 16;

/// Generate the 16x16 BGRA diagonal hatch tile (matching `fill_hatch_bgra`).
pub fn render_hatch_tile_bgra() -> Vec<u8> {
    let w = HATCH_TILE_SIZE as usize;
    let mut out = vec![0u8; w * w * 4];
    for y in 0..w {
        for x in 0..w {
            let rgba = hatch_color(x, y);
            let p = (y * w + x) * 4;
            out[p] = rgba[2];
            out[p + 1] = rgba[1];
            out[p + 2] = rgba[0];
            out[p + 3] = rgba[3];
        }
    }
    out
}

#[inline]
pub const fn hatch_color(x: usize, y: usize) -> [u8; 4] {
    if (x + y) % 16 < 3 {
        BG_STRIPE
    } else {
        BG_DARK
    }
}

/// Render a full-canvas status card into an RGBA8 buffer (`width * height * 4` bytes).
/// If `transparent_backdrop` is true (e.g., stalled badge over a frozen video frame), only the
/// centered card is opaque and the surrounding pixels are transparent (`alpha = 0`).
pub fn render_card_rgba(
    width: u32,
    height: u32,
    card: &StatusCard,
    transparent_backdrop: bool,
) -> Vec<u8> {
    let mut canvas = PixelBuf::new(width as usize, height as usize, false);
    if !transparent_backdrop {
        canvas.fill_hatch();
    }
    draw_centered_card(&mut canvas, card, transparent_backdrop);
    canvas.data
}

/// Render a full-frame status card into an existing BGRA buffer (e.g., KMS placeholder).
pub fn render_full_frame_bgra(
    buf: &mut [u8],
    stride: usize,
    width: u32,
    height: u32,
    card: &StatusCard,
) {
    let mut canvas = PixelBuf::new(width as usize, height as usize, true);
    canvas.fill_hatch();
    draw_centered_card(&mut canvas, card, false);
    let row_bytes = width as usize * 4;
    for y in 0..height as usize {
        let src = &canvas.data[y * row_bytes..(y + 1) * row_bytes];
        let dst_start = y * stride;
        if dst_start + row_bytes <= buf.len() {
            buf[dst_start..dst_start + row_bytes].copy_from_slice(src);
        }
    }
}

/// Render the full (`320x96`) hall-of-mirrors badge in BGRA format for GPU/CPU stamping.
pub fn render_mirror_badge_full_bgra() -> Vec<u8> {
    let mut canvas = PixelBuf::new(BADGE_FULL_W as usize, BADGE_FULL_H as usize, true);
    let w = BADGE_FULL_W as i32;
    let h = BADGE_FULL_H as i32;
    let accent = Accent::Blue.rgba();
    canvas.fill_rect(0, 0, w, h, CARD_BG);
    canvas.stroke_rect(0, 0, w, h, 2, CARD_BORDER);
    canvas.fill_rect(2, 2, w - 4, 3, accent);

    draw_icon(&mut canvas, Icon::Mirror, 18, 26, 36, accent);
    let text_x = 68;
    draw_text(&mut canvas, text_x, 22, "MIRROR GUARD", 2, TEXT_PRIMARY);
    draw_text(
        &mut canvas,
        text_x,
        48,
        "Viewer hidden to prevent",
        1,
        TEXT_SECONDARY,
    );
    draw_text(
        &mut canvas,
        text_x,
        62,
        "hall-of-mirrors recursion",
        1,
        TEXT_SECONDARY,
    );
    draw_text(
        &mut canvas,
        text_x,
        78,
        "Pass --no-mirror-guard to disable",
        1,
        TEXT_MUTED,
    );
    canvas.data
}

/// Render the compact (`172x44`) hall-of-mirrors badge in BGRA format for smaller visible strips.
pub fn render_mirror_badge_compact_bgra() -> Vec<u8> {
    let mut canvas = PixelBuf::new(BADGE_COMPACT_W as usize, BADGE_COMPACT_H as usize, true);
    let w = BADGE_COMPACT_W as i32;
    let h = BADGE_COMPACT_H as i32;
    let accent = Accent::Blue.rgba();
    canvas.fill_rect(0, 0, w, h, CARD_BG);
    canvas.stroke_rect(0, 0, w, h, 1, CARD_BORDER);
    canvas.fill_rect(1, 1, w - 2, 2, accent);
    draw_icon(&mut canvas, Icon::Mirror, 10, 10, 24, accent);
    draw_text(&mut canvas, 42, 13, "MIRROR GUARD", 1, TEXT_PRIMARY);
    draw_text(&mut canvas, 42, 25, "Viewer hidden", 1, TEXT_MUTED);
    canvas.data
}

/// Blit a BGRA badge buffer directly into a larger BGRA frame buffer at `(dst_x, dst_y)`.
pub fn blit_bgra(
    dst: &mut [u8],
    dst_stride: usize,
    dst_w: u32,
    dst_h: u32,
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_x: i32,
    dst_y: i32,
) {
    let x0 = dst_x.max(0) as usize;
    let y0 = dst_y.max(0) as usize;
    let x1 = (dst_x + src_w as i32).min(dst_w as i32).max(0) as usize;
    let y1 = (dst_y + src_h as i32).min(dst_h as i32).max(0) as usize;
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let sx0 = (x0 as i32 - dst_x) as usize;
    let sy0 = (y0 as i32 - dst_y) as usize;
    let copy_bytes = (x1 - x0) * 4;
    let src_stride = src_w as usize * 4;
    for row in 0..(y1 - y0) {
        let s_off = (sy0 + row) * src_stride + sx0 * 4;
        let d_off = (y0 + row) * dst_stride + x0 * 4;
        if s_off + copy_bytes <= src.len() && d_off + copy_bytes <= dst.len() {
            dst[d_off..d_off + copy_bytes].copy_from_slice(&src[s_off..s_off + copy_bytes]);
        }
    }
}

fn draw_centered_card(canvas: &mut PixelBuf, card: &StatusCard, compact_floating: bool) {
    let cw = canvas.width as i32;
    let ch = canvas.height as i32;
    if cw < 64 || ch < 48 {
        return;
    }

    let scale_title = if cw >= 460 && ch >= 220 { 2 } else { 1 };
    let scale_sub = 1;
    let max_card_w = (cw - 32).clamp(160, 620);
    let max_text_chars = ((max_card_w - 48) / (8 * scale_sub)).max(16) as usize;

    let title_lines = wrap_text(
        &card.title,
        ((max_card_w - 48) / (8 * scale_title)).max(10) as usize,
    );
    let sub_lines = wrap_text(&card.subtitle, max_text_chars);
    let hint_lines = wrap_text(&card.hint, max_text_chars);

    let icon_size = if ch >= 240 && !compact_floating {
        44
    } else if ch >= 150 {
        32
    } else {
        0
    };
    let line_h_title = 8 * scale_title + 6;
    let line_h_sub = 8 * scale_sub + 5;

    let mut content_h = 20; // top padding + accent bar
    if icon_size > 0 {
        content_h += icon_size + 14;
    }
    content_h += title_lines.len() as i32 * line_h_title + 8;
    if !sub_lines.is_empty() {
        content_h += sub_lines.len() as i32 * line_h_sub + 8;
    }
    if !hint_lines.is_empty() && ch >= 160 {
        content_h += hint_lines.len() as i32 * line_h_sub + 6;
    }
    content_h += 14; // bottom padding

    let card_h = content_h.min(ch - 20).max(44);
    let max_line_px = title_lines
        .iter()
        .map(|l| text_width(l, scale_title))
        .chain(sub_lines.iter().map(|l| text_width(l, scale_sub)))
        .chain(hint_lines.iter().map(|l| text_width(l, scale_sub)))
        .max()
        .unwrap_or(160);
    let card_w = (max_line_px + 64).clamp(240.min(max_card_w), max_card_w);

    let card_x = (cw - card_w) / 2;
    let card_y = (ch - card_h) / 2;
    let accent = card.accent.rgba();

    // Subtle drop shadow when floating over a frozen video frame.
    if compact_floating {
        canvas.fill_rect(
            card_x + 4,
            card_y + 4,
            card_w,
            card_h,
            [0x00, 0x00, 0x00, 0x88],
        );
    }

    let bg = if compact_floating {
        [0x19, 0x1b, 0x24, 0xe8]
    } else {
        CARD_BG
    };
    canvas.fill_rect(card_x, card_y, card_w, card_h, bg);
    canvas.stroke_rect(card_x, card_y, card_w, card_h, 2, CARD_BORDER);
    canvas.fill_rect(card_x + 2, card_y + 2, card_w - 4, 4, accent);

    let mut y = card_y + 18;
    if icon_size > 0 && y + icon_size < card_y + card_h - 10 {
        draw_icon(
            canvas,
            card.icon,
            card_x + (card_w - icon_size) / 2,
            y,
            icon_size,
            accent,
        );
        y += icon_size + 14;
    }
    for line in &title_lines {
        if y + 8 * scale_title > card_y + card_h - 8 {
            break;
        }
        let tx = card_x + (card_w - text_width(line, scale_title)) / 2;
        draw_text(canvas, tx, y, line, scale_title, TEXT_PRIMARY);
        y += line_h_title;
    }
    y += 6;
    for line in &sub_lines {
        if y + 8 * scale_sub > card_y + card_h - 8 {
            break;
        }
        let tx = card_x + (card_w - text_width(line, scale_sub)) / 2;
        draw_text(canvas, tx, y, line, scale_sub, TEXT_SECONDARY);
        y += line_h_sub;
    }
    if ch >= 160 {
        y += 6;
        for line in &hint_lines {
            if y + 8 * scale_sub > card_y + card_h - 8 {
                break;
            }
            let tx = card_x + (card_w - text_width(line, scale_sub)) / 2;
            draw_text(canvas, tx, y, line, scale_sub, TEXT_MUTED);
            y += line_h_sub;
        }
    }
}

fn draw_icon(canvas: &mut PixelBuf, icon: Icon, x: i32, y: i32, size: i32, color: [u8; 4]) {
    let t = (size / 12).max(2);
    match icon {
        Icon::Mirror => {
            // Two nested offset window frames with a clean diagonal slash.
            let outer = size * 3 / 4;
            canvas.stroke_rect(x, y, outer, outer, t, color);
            let off = size - outer;
            let inner_color = [
                (u16::from(color[0]) * 3 / 4) as u8,
                (u16::from(color[1]) * 3 / 4) as u8,
                (u16::from(color[2]) * 3 / 4) as u8,
                color[3],
            ];
            canvas.stroke_rect(x + off, y + off, outer, outer, t, inner_color);
            canvas.draw_line(
                x + 2,
                y + size - 3,
                x + size - 3,
                y + 2,
                t,
                TEXT_PRIMARY,
            );
        }
        Icon::WindowMinimized => {
            // Window outline with a titlebar line and a bold minimize bar at the bottom.
            canvas.stroke_rect(x, y + 2, size, size - 4, t, color);
            canvas.fill_rect(x + t, y + 2 + t, size - 2 * t, t + 2, color);
            let bar_w = size / 2;
            canvas.fill_rect(
                x + (size - bar_w) / 2,
                y + size - 2 - t * 3,
                bar_w,
                t + 1,
                TEXT_PRIMARY,
            );
        }
        Icon::WindowClosed => {
            // Window outline with an X inside.
            canvas.stroke_rect(x, y + 2, size, size - 4, t, color);
            let pad = size / 4;
            canvas.draw_line(
                x + pad,
                y + pad + 1,
                x + size - pad,
                y + size - pad - 1,
                t,
                TEXT_PRIMARY,
            );
            canvas.draw_line(
                x + size - pad,
                y + pad + 1,
                x + pad,
                y + size - pad - 1,
                t,
                TEXT_PRIMARY,
            );
        }
        Icon::DisplayOff => {
            // Monitor bezel + stand + diagonal slash.
            let screen_h = size * 3 / 4;
            canvas.stroke_rect(x, y, size, screen_h, t, color);
            let stand_w = size / 3;
            canvas.fill_rect(
                x + (size - t * 2) / 2,
                y + screen_h,
                t * 2,
                size - screen_h - t,
                color,
            );
            canvas.fill_rect(
                x + (size - stand_w) / 2,
                y + size - t,
                stand_w,
                t,
                color,
            );
            canvas.draw_line(
                x + 4,
                y + screen_h - 4,
                x + size - 4,
                y + 4,
                t,
                TEXT_PRIMARY,
            );
        }
        Icon::Lock => {
            // Shackle arch + solid lock body + keyhole.
            let shackle_w = size / 2;
            let shackle_h = size * 2 / 5;
            let sx = x + (size - shackle_w) / 2;
            canvas.stroke_rect(sx, y + 2, shackle_w, shackle_h + t, t, color);
            let body_y = y + shackle_h;
            let body_h = size - shackle_h - 2;
            canvas.fill_rect(x + 4, body_y, size - 8, body_h, color);
            let kw = (t + 1).max(3);
            canvas.fill_rect(
                x + (size - kw) / 2,
                body_y + body_h / 3,
                kw,
                body_h / 3,
                CARD_BG,
            );
        }
        Icon::Signal => {
            // Three ascending signal bars + dot.
            let bar_w = (size / 6).max(3);
            let gap = (size / 8).max(2);
            let total_w = bar_w * 3 + gap * 2;
            let bx = x + (size - total_w) / 2;
            let base = y + size - 4;
            for i in 0..3 {
                let bh = (size - 8) * (i + 1) / 3;
                let c = if i == 2 { TEXT_PRIMARY } else { color };
                canvas.fill_rect(bx + i * (bar_w + gap), base - bh, bar_w, bh, c);
            }
        }
    }
}

struct PixelBuf {
    width: usize,
    height: usize,
    bgra: bool,
    data: Vec<u8>,
}

impl PixelBuf {
    fn new(width: usize, height: usize, bgra: bool) -> Self {
        Self {
            width,
            height,
            bgra,
            data: vec![0u8; width * height * 4],
        }
    }

    #[inline]
    fn put_pixel(&mut self, x: i32, y: i32, rgba: [u8; 4]) {
        if x < 0 || y < 0 || x as usize >= self.width || y as usize >= self.height {
            return;
        }
        let p = (y as usize * self.width + x as usize) * 4;
        if self.bgra {
            self.data[p] = rgba[2];
            self.data[p + 1] = rgba[1];
            self.data[p + 2] = rgba[0];
            self.data[p + 3] = rgba[3];
        } else {
            self.data[p..p + 4].copy_from_slice(&rgba);
        }
    }

    fn fill_hatch(&mut self) {
        for y in 0..self.height {
            for x in 0..self.width {
                self.put_pixel(x as i32, y as i32, hatch_color(x, y));
            }
        }
    }

    fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgba: [u8; 4]) {
        if w <= 0 || h <= 0 {
            return;
        }
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width as i32);
        let y1 = (y + h).min(self.height as i32);
        for py in y0..y1 {
            for px in x0..x1 {
                self.put_pixel(px, py, rgba);
            }
        }
    }

    fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, t: i32, rgba: [u8; 4]) {
        self.fill_rect(x, y, w, t, rgba);
        self.fill_rect(x, y + h - t, w, t, rgba);
        self.fill_rect(x, y, t, h, rgba);
        self.fill_rect(x + w - t, y, t, h, rgba);
    }

    fn draw_line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, thickness: i32, rgba: [u8; 4]) {
        let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
        let half = thickness / 2;
        for i in 0..=steps {
            let px = x0 + (x1 - x0) * i / steps;
            let py = y0 + (y1 - y0) * i / steps;
            self.fill_rect(px - half, py - half, thickness, thickness, rgba);
        }
    }
}

fn text_width(text: &str, scale: i32) -> i32 {
    (text.chars().count() as i32) * 8 * scale
}

fn wrap_text(text: &str, max_chars: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let max_chars = max_chars.max(8);
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if current.is_empty() {
            if word.chars().count() <= max_chars {
                current.push_str(word);
            } else {
                let truncated: String = word.chars().take(max_chars.saturating_sub(3)).collect();
                lines.push(format!("{truncated}..."));
            }
        } else if current.chars().count() + 1 + word.chars().count() <= max_chars {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(std::mem::take(&mut current));
            if word.chars().count() <= max_chars {
                current.push_str(word);
            } else {
                let truncated: String = word.chars().take(max_chars.saturating_sub(3)).collect();
                lines.push(format!("{truncated}..."));
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines.truncate(3);
    lines
}

fn draw_text(canvas: &mut PixelBuf, x: i32, y: i32, text: &str, scale: i32, rgba: [u8; 4]) {
    let mut cursor_x = x;
    for ch in text.chars() {
        let glyph = glyph_8x8(ch);
        for (row, &bits) in glyph.iter().enumerate() {
            for col in 0..8 {
                if (bits & (0x80 >> col)) != 0 {
                    canvas.fill_rect(
                        cursor_x + col * scale,
                        y + row as i32 * scale,
                        scale,
                        scale,
                        rgba,
                    );
                }
            }
        }
        cursor_x += 8 * scale;
    }
}

/// Crisp public-domain 8x8 bitmap font for printable ASCII (MSB = leftmost pixel).
fn glyph_8x8(ch: char) -> [u8; 8] {
    match ch {
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '!' => [0x18, 0x3C, 0x3C, 0x18, 0x18, 0x00, 0x18, 0x00],
        '"' => [0x66, 0x66, 0x24, 0x00, 0x00, 0x00, 0x00, 0x00],
        '#' => [0x6C, 0x6C, 0xFE, 0x6C, 0xFE, 0x6C, 0x6C, 0x00],
        '$' => [0x18, 0x7E, 0xC0, 0x7C, 0x06, 0xFC, 0x18, 0x00],
        '%' => [0x00, 0xC6, 0xCC, 0x18, 0x30, 0x66, 0xC6, 0x00],
        '&' => [0x38, 0x6C, 0x38, 0x76, 0xDC, 0xCC, 0x76, 0x00],
        '\'' => [0x18, 0x18, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00],
        '(' => [0x0C, 0x18, 0x30, 0x30, 0x30, 0x18, 0x0C, 0x00],
        ')' => [0x30, 0x18, 0x0C, 0x0C, 0x0C, 0x18, 0x30, 0x00],
        '*' => [0x00, 0x66, 0x3C, 0xFF, 0x3C, 0x66, 0x00, 0x00],
        '+' => [0x00, 0x18, 0x18, 0x7E, 0x18, 0x18, 0x00, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x30],
        '-' => [0x00, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00],
        '/' => [0x06, 0x0C, 0x18, 0x30, 0x60, 0xC0, 0x80, 0x00],
        '0' => [0x7C, 0xC6, 0xCE, 0xD6, 0xE6, 0xC6, 0x7C, 0x00],
        '1' => [0x18, 0x38, 0x18, 0x18, 0x18, 0x18, 0x7E, 0x00],
        '2' => [0x7C, 0xC6, 0x06, 0x1C, 0x30, 0x66, 0xFE, 0x00],
        '3' => [0x7C, 0xC6, 0x06, 0x3C, 0x06, 0xC6, 0x7C, 0x00],
        '4' => [0x1C, 0x3C, 0x6C, 0xCC, 0xFE, 0x0C, 0x1E, 0x00],
        '5' => [0xFE, 0xC0, 0xFC, 0x06, 0x06, 0xC6, 0x7C, 0x00],
        '6' => [0x38, 0x60, 0xC0, 0xFC, 0xC6, 0xC6, 0x7C, 0x00],
        '7' => [0xFE, 0xC6, 0x0C, 0x18, 0x30, 0x30, 0x30, 0x00],
        '8' => [0x7C, 0xC6, 0xC6, 0x7C, 0xC6, 0xC6, 0x7C, 0x00],
        '9' => [0x7C, 0xC6, 0xC6, 0x7E, 0x06, 0x0C, 0x78, 0x00],
        ':' => [0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x00],
        ';' => [0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x30],
        '<' => [0x0C, 0x18, 0x30, 0x60, 0x30, 0x18, 0x0C, 0x00],
        '=' => [0x00, 0x00, 0x7E, 0x00, 0x00, 0x7E, 0x00, 0x00],
        '>' => [0x60, 0x30, 0x18, 0x0C, 0x18, 0x30, 0x60, 0x00],
        '?' => [0x7C, 0xC6, 0x0C, 0x18, 0x18, 0x00, 0x18, 0x00],
        '@' => [0x7C, 0xC6, 0xDE, 0xDE, 0xDE, 0xC0, 0x78, 0x00],
        'A' => [0x38, 0x6C, 0xC6, 0xFE, 0xC6, 0xC6, 0xC6, 0x00],
        'B' => [0xFC, 0x66, 0x66, 0x7C, 0x66, 0x66, 0xFC, 0x00],
        'C' => [0x3C, 0x66, 0xC0, 0xC0, 0xC0, 0x66, 0x3C, 0x00],
        'D' => [0xF8, 0x6C, 0x66, 0x66, 0x66, 0x6C, 0xF8, 0x00],
        'E' => [0xFE, 0x62, 0x68, 0x78, 0x68, 0x62, 0xFE, 0x00],
        'F' => [0xFE, 0x62, 0x68, 0x78, 0x68, 0x60, 0xF0, 0x00],
        'G' => [0x3C, 0x66, 0xC0, 0xCE, 0xC6, 0x66, 0x3E, 0x00],
        'H' => [0xC6, 0xC6, 0xC6, 0xFE, 0xC6, 0xC6, 0xC6, 0x00],
        'I' => [0x3C, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00],
        'J' => [0x1E, 0x0C, 0x0C, 0x0C, 0xCC, 0xCC, 0x78, 0x00],
        'K' => [0xE6, 0x66, 0x6C, 0x78, 0x6C, 0x66, 0xE6, 0x00],
        'L' => [0xF0, 0x60, 0x60, 0x60, 0x62, 0x66, 0xFE, 0x00],
        'M' => [0xC6, 0xEE, 0xFE, 0xFE, 0xD6, 0xC6, 0xC6, 0x00],
        'N' => [0xC6, 0xE6, 0xF6, 0xDE, 0xCE, 0xC6, 0xC6, 0x00],
        'O' => [0x7C, 0xC6, 0xC6, 0xC6, 0xC6, 0xC6, 0x7C, 0x00],
        'P' => [0xFC, 0x66, 0x66, 0x7C, 0x60, 0x60, 0xF0, 0x00],
        'Q' => [0x7C, 0xC6, 0xC6, 0xC6, 0xD6, 0xDE, 0x7C, 0x06],
        'R' => [0xFC, 0x66, 0x66, 0x7C, 0x6C, 0x66, 0xE6, 0x00],
        'S' => [0x7C, 0xC6, 0x60, 0x38, 0x0C, 0xC6, 0x7C, 0x00],
        'T' => [0x7E, 0x5A, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00],
        'U' => [0xC6, 0xC6, 0xC6, 0xC6, 0xC6, 0xC6, 0x7C, 0x00],
        'V' => [0xC6, 0xC6, 0xC6, 0xC6, 0x6C, 0x38, 0x10, 0x00],
        'W' => [0xC6, 0xC6, 0xD6, 0xFE, 0xFE, 0xEE, 0xC6, 0x00],
        'X' => [0xC6, 0x6C, 0x38, 0x38, 0x6C, 0xC6, 0xC6, 0x00],
        'Y' => [0x66, 0x66, 0x66, 0x3C, 0x18, 0x18, 0x3C, 0x00],
        'Z' => [0xFE, 0xC6, 0x8C, 0x18, 0x32, 0x66, 0xFE, 0x00],
        '[' => [0x3C, 0x30, 0x30, 0x30, 0x30, 0x30, 0x3C, 0x00],
        '\\' => [0xC0, 0x60, 0x30, 0x18, 0x0C, 0x06, 0x02, 0x00],
        ']' => [0x3C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x3C, 0x00],
        '^' => [0x10, 0x38, 0x6C, 0xC6, 0x00, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFE],
        '`' => [0x30, 0x18, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x00],
        'a' => [0x00, 0x00, 0x78, 0x0C, 0x7C, 0xCC, 0x76, 0x00],
        'b' => [0xE0, 0x60, 0x7C, 0x66, 0x66, 0x66, 0xDC, 0x00],
        'c' => [0x00, 0x00, 0x7C, 0xC6, 0xC0, 0xC6, 0x7C, 0x00],
        'd' => [0x1C, 0x0C, 0x7C, 0xCC, 0xCC, 0xCC, 0x76, 0x00],
        'e' => [0x00, 0x00, 0x7C, 0xC6, 0xFE, 0xC0, 0x7C, 0x00],
        'f' => [0x38, 0x6C, 0x60, 0xF8, 0x60, 0x60, 0xF0, 0x00],
        'g' => [0x00, 0x00, 0x76, 0xCC, 0xCC, 0x7C, 0x0C, 0x78],
        'h' => [0xE0, 0x60, 0x6C, 0x76, 0x66, 0x66, 0xE6, 0x00],
        'i' => [0x18, 0x00, 0x38, 0x18, 0x18, 0x18, 0x3C, 0x00],
        'j' => [0x06, 0x00, 0x0E, 0x06, 0x06, 0x66, 0x66, 0x3C],
        'k' => [0xE0, 0x60, 0x66, 0x6C, 0x78, 0x6C, 0xE6, 0x00],
        'l' => [0x38, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00],
        'm' => [0x00, 0x00, 0xEC, 0xFE, 0xD6, 0xD6, 0xC6, 0x00],
        'n' => [0x00, 0x00, 0xDC, 0x66, 0x66, 0x66, 0x66, 0x00],
        'o' => [0x00, 0x00, 0x7C, 0xC6, 0xC6, 0xC6, 0x7C, 0x00],
        'p' => [0x00, 0x00, 0xDC, 0x66, 0x66, 0x7C, 0x60, 0xF0],
        'q' => [0x00, 0x00, 0x76, 0xCC, 0xCC, 0x7C, 0x0C, 0x1E],
        'r' => [0x00, 0x00, 0xDC, 0x76, 0x60, 0x60, 0xF0, 0x00],
        's' => [0x00, 0x00, 0x7E, 0xC0, 0x7C, 0x06, 0xFC, 0x00],
        't' => [0x30, 0x30, 0xFC, 0x30, 0x30, 0x36, 0x1C, 0x00],
        'u' => [0x00, 0x00, 0xCC, 0xCC, 0xCC, 0xCC, 0x76, 0x00],
        'v' => [0x00, 0x00, 0xC6, 0xC6, 0xC6, 0x6C, 0x38, 0x00],
        'w' => [0x00, 0x00, 0xC6, 0xD6, 0xFE, 0xFE, 0x6C, 0x00],
        'x' => [0x00, 0x00, 0xC6, 0x6C, 0x38, 0x6C, 0xC6, 0x00],
        'y' => [0x00, 0x00, 0xC6, 0xC6, 0xC6, 0x7E, 0x0C, 0x78],
        'z' => [0x00, 0x00, 0xFE, 0x8C, 0x18, 0x32, 0xFE, 0x00],
        '{' => [0x0E, 0x18, 0x18, 0x70, 0x18, 0x18, 0x0E, 0x00],
        '|' => [0x18, 0x18, 0x18, 0x00, 0x18, 0x18, 0x18, 0x00],
        '}' => [0x70, 0x18, 0x18, 0x0E, 0x18, 0x18, 0x70, 0x00],
        '~' => [0x76, 0xDC, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        _ => [0x7C, 0xC6, 0x0C, 0x18, 0x18, 0x00, 0x18, 0x00], // '?'
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_non_black_status_cards_for_every_condition() {
        let statuses = [
            StreamStatus::WindowMinimized {
                id: 0x400002,
                title: "Firefox".into(),
            },
            StreamStatus::WindowClosed { id: 0x400002 },
            StreamStatus::AppMinimized {
                app: "Firefox".into(),
            },
            StreamStatus::WaitingForApp {
                app: "Firefox".into(),
            },
            StreamStatus::ScreenUnavailable {
                name: "DP-1".into(),
            },
            StreamStatus::ScreenLocked {
                locker: "i3lock".into(),
            },
            StreamStatus::DisplayAsleep,
            StreamStatus::CaptureRetrying {
                detail: "window resized".into(),
            },
            StreamStatus::MirrorGuardPaused,
        ];
        assert!(StatusCard::from_status(&StreamStatus::Active).is_none());
        for status in &statuses {
            let card = StatusCard::from_status(status).expect("non-active status produces card");
            let rgba = render_card_rgba(640, 360, &card, false);
            assert_eq!(rgba.len(), 640 * 360 * 4);
            // Verify bright primary text pixels and accent pixels were actually rendered.
            let has_text = rgba
                .chunks_exact(4)
                .any(|p| p == TEXT_PRIMARY);
            let has_accent = rgba
                .chunks_exact(4)
                .any(|p| p == card.accent.rgba());
            assert!(has_text, "missing text pixels for {status:?}");
            assert!(has_accent, "missing accent pixels for {status:?}");
        }
    }

    #[test]
    fn mirror_guard_badges_and_hatch_tile_have_expected_pixels() {
        let full = render_mirror_badge_full_bgra();
        assert_eq!(full.len(), (BADGE_FULL_W * BADGE_FULL_H * 4) as usize);
        let text_bgra = [TEXT_PRIMARY[2], TEXT_PRIMARY[1], TEXT_PRIMARY[0], TEXT_PRIMARY[3]];
        assert!(full.chunks_exact(4).any(|p| p == text_bgra));

        let compact = render_mirror_badge_compact_bgra();
        assert_eq!(compact.len(), (BADGE_COMPACT_W * BADGE_COMPACT_H * 4) as usize);
        assert!(compact.chunks_exact(4).any(|p| p == text_bgra));

        let tile = render_hatch_tile_bgra();
        assert_eq!(tile.len(), (HATCH_TILE_SIZE * HATCH_TILE_SIZE * 4) as usize);
        let dark_bgra = [BG_DARK[2], BG_DARK[1], BG_DARK[0], BG_DARK[3]];
        let stripe_bgra = [BG_STRIPE[2], BG_STRIPE[1], BG_STRIPE[0], BG_STRIPE[3]];
        assert!(tile.chunks_exact(4).any(|p| p == dark_bgra));
        assert!(tile.chunks_exact(4).any(|p| p == stripe_bgra));
    }

    #[test]
    fn transparent_floating_card_keeps_outer_corners_transparent() {
        let rgba = render_card_rgba(640, 360, &StatusCard::stalled(5), true);
        // Top-left corner outside centered card must remain fully transparent.
        assert_eq!(&rgba[0..4], &[0, 0, 0, 0]);
        // Center card must contain opaque text pixels.
        assert!(rgba.chunks_exact(4).any(|p| p == TEXT_PRIMARY));
    }
}
