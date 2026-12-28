//! Self-contained, zero-dependency status card and placeholder renderer.
//!
//! Renders crisp dark-slate cards with diagonal hatching, geometric icons, and a built-in 8x8
//! bitmap font directly into RGBA (for OpenGL viewer overlays) or BGRA (for X11 MIT-SHM, DRI3
//! GPU badge pixmaps, and DRM KMS placeholders).

use crate::{
    clipboard::ClipboardDirection,
    hotkeys::{HotkeyAction, HotkeyConfig},
    protocol::{HostAction, Selection, Source, StreamStatus},
};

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

/// Action triggered when clicking a button on a viewer overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardAction {
    Host(HostAction),
    CloseViewer,
    SwitchSelection(Selection),
    ToggleFullscreen,
    ToggleGrab,
    ToggleInput,
    ToggleClipboardSend,
    SendClipboardOnce,
    ToggleMic,
    ToggleWebcam,
    RunHotkey(HotkeyAction),
    ToggleSwitcher,
    ToggleCheatsheet,
    ToggleSendKeys,
    SendRemoteKeys {
        label: String,
        keysyms: Vec<u64>,
    },
    CloseOverlay,
}

/// Interactive button rendered inside a viewer status card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardButton {
    pub label: String,
    pub action: CardAction,
    pub primary: bool,
}

/// Hit-test rectangle (in viewer window pixels) returned when rendering a status card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ButtonHit {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub action: CardAction,
}

impl ButtonHit {
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }
}

/// Logical description of a rendered placeholder or status card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusCard {
    pub icon: Icon,
    pub accent: Accent,
    pub title: String,
    pub subtitle: String,
    pub hint: String,
    pub buttons: Vec<CardButton>,
    pub footer_lines: Vec<String>,
}

impl StatusCard {
    pub fn mirror_guard_kms() -> Self {
        Self {
            icon: Icon::Mirror,
            accent: Accent::Blue,
            title: "HALL OF MIRRORS GUARD".into(),
            subtitle: "KMS scanout paused while viewer overlaps this display".into(),
            hint: "Move viewer to another monitor or pass --no-mirror-guard".into(),
            buttons: Vec::new(),
            footer_lines: Vec::new(),
        }
    }

    pub fn connecting(target_label: Option<&str>, hotkeys: Option<&HotkeyConfig>) -> Self {
        let footer_lines = hotkeys
            .filter(|h| h.is_enabled())
            .map(|h| h.compact_cheatsheet_lines())
            .unwrap_or_default();
        Self {
            icon: Icon::Signal,
            accent: Accent::Blue,
            title: "WAITING FOR VIDEO".into(),
            subtitle: match target_label {
                Some(label) if !label.is_empty() => format!("Starting stream for {label}"),
                _ => "Waiting for first video frame from host".into(),
            },
            hint: "Streaming will begin automatically".into(),
            buttons: Vec::new(),
            footer_lines,
        }
    }

    pub fn stalled(seconds: u64) -> Self {
        Self {
            icon: Icon::Signal,
            accent: Accent::Amber,
            title: "VIDEO STALLED".into(),
            subtitle: format!("No frames received for {seconds}s"),
            hint: "Waiting for next keyframe or host recovery".into(),
            buttons: vec![CardButton {
                label: "RETRY NOW".into(),
                action: CardAction::Host(HostAction::RefreshSources),
                primary: true,
            }],
            footer_lines: Vec::new(),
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
                buttons: vec![
                    CardButton {
                        label: "RESTORE".into(),
                        action: CardAction::Host(HostAction::RestoreWindow {
                            id: *id,
                            maximize: false,
                        }),
                        primary: true,
                    },
                    CardButton {
                        label: "MAXIMIZE".into(),
                        action: CardAction::Host(HostAction::RestoreWindow {
                            id: *id,
                            maximize: true,
                        }),
                        primary: false,
                    },
                ],
                footer_lines: Vec::new(),
            }),
            StreamStatus::WindowClosed { id } => Some(Self {
                icon: Icon::WindowClosed,
                accent: Accent::Coral,
                title: "WINDOW CLOSED".into(),
                subtitle: format!("Window 0x{id:x} no longer exists on the host"),
                hint: "Close this viewer or pick another window".into(),
                buttons: vec![CardButton {
                    label: "CLOSE VIEWER".into(),
                    action: CardAction::CloseViewer,
                    primary: false,
                }],
                footer_lines: Vec::new(),
            }),
            StreamStatus::AppMinimized { app } => Some(Self {
                icon: Icon::WindowMinimized,
                accent: Accent::Amber,
                title: "APPLICATION MINIMIZED".into(),
                subtitle: format!("All {app} windows are minimized or hidden"),
                hint: "Restore a window or switch to its workspace to resume".into(),
                buttons: vec![
                    CardButton {
                        label: "RESTORE APP".into(),
                        action: CardAction::Host(HostAction::RestoreApp {
                            app: app.clone(),
                            maximize: false,
                        }),
                        primary: true,
                    },
                    CardButton {
                        label: "MAXIMIZE".into(),
                        action: CardAction::Host(HostAction::RestoreApp {
                            app: app.clone(),
                            maximize: true,
                        }),
                        primary: false,
                    },
                ],
                footer_lines: Vec::new(),
            }),
            StreamStatus::WaitingForApp { app } => Some(Self {
                icon: Icon::Signal,
                accent: Accent::Blue,
                title: "WAITING FOR APPLICATION".into(),
                subtitle: format!("No visible {app} windows on the host"),
                hint: "Open a window for this app, or choose another app or display".into(),
                buttons: vec![
                    CardButton {
                        label: "SWITCH SOURCE".into(),
                        action: CardAction::ToggleSwitcher,
                        primary: true,
                    },
                    CardButton {
                        label: "REFRESH".into(),
                        action: CardAction::Host(HostAction::RefreshSources),
                        primary: false,
                    },
                ],
                footer_lines: Vec::new(),
            }),
            StreamStatus::ScreenUnavailable { name } => Some(Self {
                icon: Icon::DisplayOff,
                accent: Accent::Coral,
                title: "DISPLAY UNAVAILABLE".into(),
                subtitle: format!("Monitor {name} is disconnected or disabled"),
                hint: "Reconnect the display, or choose another display or app".into(),
                buttons: vec![
                    CardButton {
                        label: "SWITCH SOURCE".into(),
                        action: CardAction::ToggleSwitcher,
                        primary: true,
                    },
                    CardButton {
                        label: "REFRESH".into(),
                        action: CardAction::Host(HostAction::RefreshSources),
                        primary: false,
                    },
                ],
                footer_lines: Vec::new(),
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
                hint: "Waiting for lock screen video - wake display if asleep".into(),
                buttons: vec![CardButton {
                    label: "WAKE SCREEN".into(),
                    action: CardAction::Host(HostAction::WakeDisplay),
                    primary: false,
                }],
                footer_lines: Vec::new(),
            }),
            StreamStatus::DisplayAsleep => Some(Self {
                icon: Icon::DisplayOff,
                accent: Accent::Amber,
                title: "HOST DISPLAY ASLEEP".into(),
                subtitle: "Host monitor is in DPMS power-saving mode".into(),
                hint: "Click Wake Display or press any key to wake".into(),
                buttons: vec![CardButton {
                    label: "WAKE DISPLAY".into(),
                    action: CardAction::Host(HostAction::WakeDisplay),
                    primary: true,
                }],
                footer_lines: Vec::new(),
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
                buttons: vec![CardButton {
                    label: "RETRY NOW".into(),
                    action: CardAction::Host(HostAction::RefreshSources),
                    primary: true,
                }],
                footer_lines: Vec::new(),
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

/// Base (1x @ 96 DPI) dimensions for pre-rendered host-side mirror-guard badges.
pub const BADGE_FULL_W: u32 = 320;
pub const BADGE_FULL_H: u32 = 96;
pub const BADGE_COMPACT_W: u32 = 172;
pub const BADGE_COMPACT_H: u32 = 44;

/// Base (1x @ 96 DPI) repeating diagonal hatch tile size.
pub const HATCH_TILE_SIZE: u32 = 16;

/// Quantize a floating-point DPI scale factor into a crisp integer pixel multiplier (1..=4).
#[inline]
pub fn quantize_scale(dpi_scale: f32) -> u32 {
    if !dpi_scale.is_finite() {
        return 1;
    }
    dpi_scale.round().clamp(1.0, 4.0) as u32
}

#[inline]
pub fn badge_full_size(scale: u32) -> (u32, u32) {
    let s = scale.clamp(1, 4);
    (BADGE_FULL_W * s, BADGE_FULL_H * s)
}

#[inline]
pub fn badge_compact_size(scale: u32) -> (u32, u32) {
    let s = scale.clamp(1, 4);
    (BADGE_COMPACT_W * s, BADGE_COMPACT_H * s)
}

#[inline]
pub fn hatch_tile_size(scale: u32) -> u32 {
    HATCH_TILE_SIZE * scale.clamp(1, 4)
}

/// Generate the repeating BGRA diagonal hatch tile scaled by `scale` (1..=4).
pub fn render_hatch_tile_bgra(scale: u32) -> Vec<u8> {
    let s = scale.clamp(1, 4);
    let w = (HATCH_TILE_SIZE * s) as usize;
    let mut out = vec![0u8; w * w * 4];
    for y in 0..w {
        for x in 0..w {
            let rgba = hatch_color(x, y, s);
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
pub const fn hatch_color(x: usize, y: usize, scale: u32) -> [u8; 4] {
    let s = if scale < 1 {
        1
    } else if scale > 4 {
        4
    } else {
        scale
    } as usize;
    if (x + y) % (16 * s) < (3 * s) {
        BG_STRIPE
    } else {
        BG_DARK
    }
}

/// Render a full-canvas status card into an RGBA8 buffer (`width * height * 4` bytes), scaled for
/// `dpi_scale` (1.0 = 96 DPI, 2.0 = 192 DPI, etc.). If `transparent_backdrop` is true (e.g.,
/// stalled badge over a frozen video frame), surrounding pixels remain transparent (`alpha = 0`).
#[cfg(test)]
pub fn render_card_rgba(
    width: u32,
    height: u32,
    card: &StatusCard,
    transparent_backdrop: bool,
    dpi_scale: f32,
) -> Vec<u8> {
    render_card_rgba_interactive(width, height, card, transparent_backdrop, dpi_scale, None, None).0
}

/// Render a full-canvas status card into an RGBA8 buffer and return hit-test rectangles for any
/// clickable action buttons inside the card.
pub fn render_card_rgba_interactive(
    width: u32,
    height: u32,
    card: &StatusCard,
    transparent_backdrop: bool,
    dpi_scale: f32,
    hovered_button: Option<usize>,
    pressed_button: Option<usize>,
) -> (Vec<u8>, Vec<ButtonHit>) {
    let scale = effective_card_scale(width, height, dpi_scale);
    let mut canvas = PixelBuf::new(width as usize, height as usize, false);
    if !transparent_backdrop {
        canvas.fill_hatch(quantize_scale(scale));
    }
    let hits = draw_centered_card(
        &mut canvas,
        card,
        transparent_backdrop,
        scale,
        hovered_button,
        pressed_button,
    );
    (canvas.data, hits)
}

/// Render a full-frame status card into an existing BGRA buffer (e.g., KMS placeholder), scaled
/// for `dpi_scale`.
pub fn render_full_frame_bgra(
    buf: &mut [u8],
    stride: usize,
    width: u32,
    height: u32,
    card: &StatusCard,
    dpi_scale: f32,
) {
    let scale = effective_card_scale(width, height, dpi_scale);
    let mut canvas = PixelBuf::new(width as usize, height as usize, true);
    canvas.fill_hatch(quantize_scale(scale));
    let _ = draw_centered_card(&mut canvas, card, false, scale, None, None);
    let row_bytes = width as usize * 4;
    for y in 0..height as usize {
        let src = &canvas.data[y * row_bytes..(y + 1) * row_bytes];
        let dst_start = y * stride;
        if dst_start + row_bytes <= buf.len() {
            buf[dst_start..dst_start + row_bytes].copy_from_slice(src);
        }
    }
}

/// Combine X11 DPI scale with a gentle resolution floor so even EDID-less 4K canvases never show
/// tiny 8px fonts, while clamping to `1.0..=4.0`.
fn effective_card_scale(width: u32, height: u32, dpi_scale: f32) -> f32 {
    let dpi = if dpi_scale.is_finite() {
        dpi_scale.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let res_floor = (width as f32 / 1920.0)
        .min(height as f32 / 1080.0)
        .clamp(1.0, 2.0);
    dpi.max(res_floor).clamp(1.0, 4.0)
}

/// Render the full (`320*s x 96*s`) hall-of-mirrors badge in BGRA format for GPU/CPU stamping.
pub fn render_mirror_badge_full_bgra(scale: u32) -> Vec<u8> {
    let s = scale.clamp(1, 4) as i32;
    let (bw, bh) = badge_full_size(s as u32);
    let mut canvas = PixelBuf::new(bw as usize, bh as usize, true);
    let w = bw as i32;
    let h = bh as i32;
    let accent = Accent::Blue.rgba();
    canvas.fill_rect(0, 0, w, h, CARD_BG);
    canvas.stroke_rect(0, 0, w, h, 2 * s, CARD_BORDER);
    canvas.fill_rect(2 * s, 2 * s, w - 4 * s, 3 * s, accent);

    draw_icon(&mut canvas, Icon::Mirror, 18 * s, 26 * s, 36 * s, accent);
    let text_x = 68 * s;
    draw_text(
        &mut canvas,
        text_x,
        22 * s,
        "MIRROR GUARD",
        2 * s,
        TEXT_PRIMARY,
    );
    draw_text(
        &mut canvas,
        text_x,
        48 * s,
        "Viewer hidden to prevent",
        s,
        TEXT_SECONDARY,
    );
    draw_text(
        &mut canvas,
        text_x,
        62 * s,
        "hall-of-mirrors recursion",
        s,
        TEXT_SECONDARY,
    );
    draw_text(
        &mut canvas,
        text_x,
        78 * s,
        "Pass --no-mirror-guard to disable",
        s,
        TEXT_MUTED,
    );
    canvas.data
}

/// Render the compact (`172*s x 44*s`) hall-of-mirrors badge in BGRA format for smaller strips.
pub fn render_mirror_badge_compact_bgra(scale: u32) -> Vec<u8> {
    let s = scale.clamp(1, 4) as i32;
    let (bw, bh) = badge_compact_size(s as u32);
    let mut canvas = PixelBuf::new(bw as usize, bh as usize, true);
    let w = bw as i32;
    let h = bh as i32;
    let accent = Accent::Blue.rgba();
    canvas.fill_rect(0, 0, w, h, CARD_BG);
    canvas.stroke_rect(0, 0, w, h, s, CARD_BORDER);
    canvas.fill_rect(s, s, w - 2 * s, 2 * s, accent);
    draw_icon(&mut canvas, Icon::Mirror, 10 * s, 10 * s, 24 * s, accent);
    draw_text(
        &mut canvas,
        42 * s,
        13 * s,
        "MIRROR GUARD",
        s,
        TEXT_PRIMARY,
    );
    draw_text(&mut canvas, 42 * s, 25 * s, "Viewer hidden", s, TEXT_MUTED);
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

fn blend_rgb(a: [u8; 4], b: [u8; 4], num: u32, den: u32) -> [u8; 4] {
    let inv = den.saturating_sub(num);
    [
        ((u32::from(a[0]) * inv + u32::from(b[0]) * num) / den) as u8,
        ((u32::from(a[1]) * inv + u32::from(b[1]) * num) / den) as u8,
        ((u32::from(a[2]) * inv + u32::from(b[2]) * num) / den) as u8,
        0xff,
    ]
}

fn draw_centered_card(
    canvas: &mut PixelBuf,
    card: &StatusCard,
    compact_floating: bool,
    dpi_scale: f32,
    hovered_button: Option<usize>,
    pressed_button: Option<usize>,
) -> Vec<ButtonHit> {
    let cw = canvas.width as i32;
    let ch = canvas.height as i32;
    if cw < 64 || ch < 48 {
        return Vec::new();
    }

    // Fit scale smoothly so HiDPI cards stay bold and legible on 4K/HiDPI screens while never
    // overflowing if the user shrinks the viewer window down to a small size.
    let fit_limit = ((cw as f32 / 460.0).min(ch as f32 / 260.0)).max(0.5);
    let s = dpi_scale.min(fit_limit).clamp(1.0, 4.0);
    let px = |base: f32| -> i32 { (base * s).round().max(1.0) as i32 };

    let scale_title = if cw >= px(320.0) && ch >= px(160.0) {
        (2.0 * s).round().clamp(1.0, 8.0) as i32
    } else {
        s.round().clamp(1.0, 4.0) as i32
    };
    let scale_sub = s.round().clamp(1.0, 4.0) as i32;

    let margin_x = px(20.0);
    let pad_x = px(32.0);
    let max_card_w = (cw - margin_x * 2).clamp(160.min(cw - 8), px(640.0));
    let inner_w = (max_card_w - pad_x * 2).max(64);
    let max_title_chars = (inner_w / (8 * scale_title)).max(10) as usize;
    let max_sub_chars = (inner_w / (8 * scale_sub)).max(14) as usize;

    let title_lines = wrap_text(&card.title, max_title_chars);
    let sub_lines = wrap_text(&card.subtitle, max_sub_chars);
    let hint_lines = wrap_text(&card.hint, max_sub_chars);

    let icon_size = if ch >= px(240.0) && !compact_floating {
        px(48.0)
    } else if ch >= px(150.0) {
        px(32.0)
    } else {
        0
    };
    let line_h_title = 8 * scale_title + px(6.0);
    let line_h_sub = 8 * scale_sub + px(5.0);
    let border_t = px(2.0);
    let accent_h = px(4.0);

    let btn_pad_x = px(18.0);
    let btn_gap = px(12.0);
    let btn_h = 8 * scale_sub + px(16.0);
    let show_buttons = !card.buttons.is_empty() && ch >= px(140.0) && cw >= px(200.0);
    let btn_widths: Vec<i32> = if show_buttons {
        card.buttons
            .iter()
            .map(|b| (text_width(&b.label, scale_sub) + btn_pad_x * 2).max(px(96.0)))
            .collect()
    } else {
        Vec::new()
    };
    let btn_row_w = if btn_widths.is_empty() {
        0
    } else {
        btn_widths.iter().sum::<i32>() + btn_gap * (btn_widths.len() as i32 - 1)
    };

    let mut content_h = px(22.0); // top padding + accent bar
    if icon_size > 0 {
        content_h += icon_size + px(16.0);
    }
    content_h += title_lines.len() as i32 * line_h_title + px(8.0);
    if !sub_lines.is_empty() {
        content_h += sub_lines.len() as i32 * line_h_sub + px(8.0);
    }
    let show_hint = !hint_lines.is_empty() && ch >= px(160.0);
    if show_hint {
        content_h += hint_lines.len() as i32 * line_h_sub + px(6.0);
    }
    if show_buttons {
        content_h += px(10.0) + btn_h + px(6.0);
    }
    let show_footer = !card.footer_lines.is_empty() && ch >= px(210.0);
    let footer_wrapped: Vec<String> = if show_footer {
        card.footer_lines
            .iter()
            .flat_map(|line| wrap_text(line, max_sub_chars))
            .take(4)
            .collect()
    } else {
        Vec::new()
    };
    if !footer_wrapped.is_empty() {
        content_h += px(16.0) + footer_wrapped.len() as i32 * line_h_sub + px(4.0);
    }
    content_h += px(16.0); // bottom padding

    let card_h = content_h.min(ch - px(16.0)).max(44);
    let max_line_px = title_lines
        .iter()
        .map(|l| text_width(l, scale_title))
        .chain(sub_lines.iter().map(|l| text_width(l, scale_sub)))
        .chain(hint_lines.iter().map(|l| text_width(l, scale_sub)))
        .chain(footer_wrapped.iter().map(|l| text_width(l, scale_sub)))
        .chain(std::iter::once(btn_row_w))
        .max()
        .unwrap_or(px(180.0));
    let min_card_w = px(260.0).min(max_card_w);
    let card_w = (max_line_px + pad_x * 2).clamp(min_card_w, max_card_w);

    let card_x = (cw - card_w) / 2;
    let card_y = (ch - card_h) / 2;
    let accent = card.accent.rgba();

    // Subtle drop shadow when floating over a frozen video frame.
    if compact_floating {
        let shadow = px(4.0);
        canvas.fill_rect(
            card_x + shadow,
            card_y + shadow,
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
    canvas.stroke_rect(card_x, card_y, card_w, card_h, border_t, CARD_BORDER);
    canvas.fill_rect(
        card_x + border_t,
        card_y + border_t,
        card_w - border_t * 2,
        accent_h,
        accent,
    );

    let bottom_limit = if show_buttons {
        card_y + card_h - px(16.0) - btn_h - px(8.0)
    } else {
        card_y + card_h - px(8.0)
    };

    let mut y = card_y + px(20.0);
    if icon_size > 0 && y + icon_size < bottom_limit {
        draw_icon(
            canvas,
            card.icon,
            card_x + (card_w - icon_size) / 2,
            y,
            icon_size,
            accent,
        );
        y += icon_size + px(16.0);
    }
    for line in &title_lines {
        if y + 8 * scale_title > bottom_limit {
            break;
        }
        let tx = card_x + (card_w - text_width(line, scale_title)) / 2;
        draw_text(canvas, tx, y, line, scale_title, TEXT_PRIMARY);
        y += line_h_title;
    }
    y += px(6.0);
    for line in &sub_lines {
        if y + 8 * scale_sub > bottom_limit {
            break;
        }
        let tx = card_x + (card_w - text_width(line, scale_sub)) / 2;
        draw_text(canvas, tx, y, line, scale_sub, TEXT_SECONDARY);
        y += line_h_sub;
    }
    if show_hint {
        y += px(6.0);
        for line in &hint_lines {
            if y + 8 * scale_sub > bottom_limit {
                break;
            }
            let tx = card_x + (card_w - text_width(line, scale_sub)) / 2;
            draw_text(canvas, tx, y, line, scale_sub, TEXT_MUTED);
            y += line_h_sub;
        }
    }

    let mut hits = Vec::new();
    if show_buttons && !btn_widths.is_empty() {
        let btn_y = (y + px(12.0)).min(card_y + card_h - px(16.0) - btn_h);
        let avail_w = (card_w - pad_x * 2).max(64);
        let total_w = btn_row_w.min(avail_w);
        let mut bx = card_x + (card_w - total_w) / 2;
        let btn_border = px(1.5);
        for (idx, (btn, &raw_w)) in card.buttons.iter().zip(btn_widths.iter()).enumerate() {
            let bw = if btn_row_w > avail_w && btn_row_w > 0 {
                (raw_w * avail_w / btn_row_w).max(px(64.0))
            } else {
                raw_w
            };
            let is_pressed = pressed_button == Some(idx);
            let is_hovered = hovered_button == Some(idx);
            let (fill, border, fg) = if btn.primary {
                let base_fill = blend_rgb(CARD_BG, accent, 35, 100);
                if is_pressed {
                    (
                        blend_rgb(CARD_BG, accent, 25, 100),
                        accent,
                        TEXT_PRIMARY,
                    )
                } else if is_hovered {
                    (
                        blend_rgb(CARD_BG, accent, 55, 100),
                        blend_rgb(accent, TEXT_PRIMARY, 35, 100),
                        TEXT_PRIMARY,
                    )
                } else {
                    (base_fill, accent, TEXT_PRIMARY)
                }
            } else if is_pressed {
                ([0x22, 0x25, 0x32, 0xff], CARD_BORDER, TEXT_SECONDARY)
            } else if is_hovered {
                (
                    [0x36, 0x3b, 0x4e, 0xff],
                    blend_rgb(CARD_BORDER, TEXT_PRIMARY, 30, 100),
                    TEXT_PRIMARY,
                )
            } else {
                ([0x29, 0x2d, 0x3c, 0xff], CARD_BORDER, TEXT_PRIMARY)
            };
            canvas.fill_rect(bx, btn_y, bw, btn_h, fill);
            canvas.stroke_rect(bx, btn_y, bw, btn_h, btn_border, border);
            let label_w = text_width(&btn.label, scale_sub);
            let lx = bx + (bw - label_w) / 2;
            let ly = btn_y + (btn_h - 8 * scale_sub) / 2 + i32::from(is_pressed);
            draw_text(canvas, lx, ly, &btn.label, scale_sub, fg);
            hits.push(ButtonHit {
                x: bx,
                y: btn_y,
                width: bw,
                height: btn_h,
                action: btn.action.clone(),
            });
            bx += bw + btn_gap;
        }
        y = btn_y + btn_h;
    }
    if !footer_wrapped.is_empty() && y + px(16.0) + 8 * scale_sub <= card_y + card_h - px(8.0) {
        let div_y = y + px(8.0);
        canvas.fill_rect(
            card_x + pad_x,
            div_y,
            card_w - pad_x * 2,
            px(1.0),
            CARD_BORDER,
        );
        let mut fy = div_y + px(8.0);
        for line in &footer_wrapped {
            if fy + 8 * scale_sub > card_y + card_h - px(6.0) {
                break;
            }
            let tx = card_x + (card_w - text_width(line, scale_sub)) / 2;
            draw_text(canvas, tx, fy, line, scale_sub, TEXT_SECONDARY);
            fy += line_h_sub;
        }
    }
    hits
}

/// Render a sleek DPI-aware floating pill banner at the top-center of the viewer window
/// (transparent everywhere else), used for the brief post-first-frame hotkey cheatsheet HUD and
/// monitor/mode switch toasts.
pub fn render_top_banner_rgba(
    width: u32,
    height: u32,
    title: &str,
    lines: &[String],
    accent: Accent,
    dpi_scale: f32,
) -> Vec<u8> {
    let mut canvas = PixelBuf::new(width as usize, height as usize, false);
    let cw = width as i32;
    let ch = height as i32;
    if cw < 120 || ch < 60 {
        return canvas.data;
    }

    let scale = effective_card_scale(width, height, dpi_scale);
    let fit_limit = ((cw as f32 / 560.0).min(ch as f32 / 320.0)).max(0.5);
    let s = scale.min(fit_limit).clamp(1.0, 3.0);
    let px = |base: f32| -> i32 { (base * s).round().max(1.0) as i32 };
    let text_scale = s.round().clamp(1.0, 3.0) as i32;
    let pad_x = px(18.0);
    let pad_y = px(10.0);
    let line_h = 8 * text_scale + px(5.0);
    let border_t = px(1.5);
    let accent_h = px(3.0);

    let max_w = (cw - px(32.0)).clamp(120, px(760.0));
    let max_chars = ((max_w - pad_x * 2) / (8 * text_scale)).max(14) as usize;
    let wrapped: Vec<String> = lines
        .iter()
        .flat_map(|l| wrap_text(l, max_chars))
        .take(3)
        .collect();

    let title_w = if title.is_empty() {
        0
    } else {
        text_width(title, text_scale)
    };
    let max_line_px = wrapped
        .iter()
        .map(|l| text_width(l, text_scale))
        .chain(std::iter::once(title_w))
        .max()
        .unwrap_or(px(160.0));
    let pill_w = (max_line_px + pad_x * 2).clamp(px(180.0).min(max_w), max_w);
    let mut pill_h = pad_y * 2 + accent_h + wrapped.len() as i32 * line_h;
    if !title.is_empty() {
        pill_h += line_h + px(2.0);
    }
    pill_h = pill_h.min(ch / 3).max(32);

    let pill_x = (cw - pill_w) / 2;
    let pill_y = px(16.0);
    let accent_rgba = accent.rgba();

    let shadow = px(3.0);
    canvas.fill_rect(
        pill_x + shadow,
        pill_y + shadow,
        pill_w,
        pill_h,
        [0x00, 0x00, 0x00, 0x80],
    );
    canvas.fill_rect(pill_x, pill_y, pill_w, pill_h, [0x16, 0x18, 0x22, 0xe8]);
    canvas.stroke_rect(pill_x, pill_y, pill_w, pill_h, border_t, CARD_BORDER);
    canvas.fill_rect(
        pill_x + border_t,
        pill_y + border_t,
        pill_w - border_t * 2,
        accent_h,
        accent_rgba,
    );

    let mut y = pill_y + border_t + accent_h + pad_y - px(2.0);
    if !title.is_empty() && y + 8 * text_scale <= pill_y + pill_h - px(4.0) {
        let tx = pill_x + (pill_w - title_w) / 2;
        draw_text(&mut canvas, tx, y, title, text_scale, TEXT_PRIMARY);
        y += line_h + px(2.0);
    }
    for line in &wrapped {
        if y + 8 * text_scale > pill_y + pill_h - px(4.0) {
            break;
        }
        let tx = pill_x + (pill_w - text_width(line, text_scale)) / 2;
        draw_text(&mut canvas, tx, y, line, text_scale, TEXT_SECONDARY);
        y += line_h;
    }
    canvas.data
}

/// Render a compact clickable top-right corner indicator pill (transparent everywhere else),
/// used to keep active opt-in modes such as two-way clipboard sync unmistakable on screen.
pub fn render_corner_badge_rgba(
    width: u32,
    height: u32,
    label: &str,
    accent: Accent,
    action: CardAction,
    hovered: Option<usize>,
    pressed: Option<usize>,
    dpi_scale: f32,
) -> (Vec<u8>, Vec<ButtonHit>) {
    let mut canvas = PixelBuf::new(width as usize, height as usize, false);
    let cw = width as i32;
    let ch = height as i32;
    if cw < 120 || ch < 60 || label.is_empty() {
        return (canvas.data, Vec::new());
    }
    let scale = effective_card_scale(width, height, dpi_scale);
    let fit_limit = ((cw as f32 / 640.0).min(ch as f32 / 360.0)).max(0.5);
    let s = scale.min(fit_limit).clamp(1.0, 2.5);
    let px = |base: f32| -> i32 { (base * s).round().max(1.0) as i32 };
    let text_scale = s.round().clamp(1.0, 2.0) as i32;

    let pad_x = px(12.0);
    let pad_y = px(7.0);
    let margin = px(14.0);
    let border_t = px(1.5);
    let pill_w = (text_width(label, text_scale) + pad_x * 2).min(cw - margin * 2);
    let pill_h = 8 * text_scale + pad_y * 2;
    let pill_x = (cw - margin - pill_w).max(margin);
    let pill_y = margin;

    let accent_rgba = accent.rgba();
    let is_pressed = pressed == Some(0);
    let is_hovered = hovered == Some(0);
    let (fill, border) = if is_pressed {
        (blend_rgb(CARD_BG, accent_rgba, 30, 100), accent_rgba)
    } else if is_hovered {
        (
            blend_rgb(CARD_BG, accent_rgba, 48, 100),
            blend_rgb(accent_rgba, TEXT_PRIMARY, 30, 100),
        )
    } else {
        (blend_rgb([0x16, 0x18, 0x22, 0xe8], accent_rgba, 22, 100), accent_rgba)
    };
    let shadow = px(2.0);
    canvas.fill_rect(
        pill_x + shadow,
        pill_y + shadow,
        pill_w,
        pill_h,
        [0x00, 0x00, 0x00, 0x80],
    );
    canvas.fill_rect(pill_x, pill_y, pill_w, pill_h, fill);
    canvas.stroke_rect(pill_x, pill_y, pill_w, pill_h, border_t, border);
    let lx = pill_x + (pill_w - text_width(label, text_scale)).max(4) / 2;
    let ly = pill_y + (pill_h - 8 * text_scale) / 2 + i32::from(is_pressed);
    draw_text(&mut canvas, lx, ly, label, text_scale, TEXT_PRIMARY);

    let hits = vec![ButtonHit {
        x: pill_x,
        y: pill_y,
        width: pill_w,
        height: pill_h,
        action,
    }];
    (canvas.data, hits)
}

/// Render the full interactive DPI-aware Hotkey Cheatsheet modal over a dimmed translucent
/// backdrop, with live search/filtering when opened as a modal (`!hold_mode`), returning
/// `(rgba, interactive_button_hits)`.
#[allow(clippy::too_many_arguments)]
pub fn render_cheatsheet_rgba(
    width: u32,
    height: u32,
    config: &HotkeyConfig,
    hold_mode: bool,
    query: &str,
    selected: usize,
    hovered: Option<usize>,
    pressed: Option<usize>,
    dpi_scale: f32,
) -> (Vec<u8>, Vec<ButtonHit>) {
    let mut canvas = PixelBuf::new(width as usize, height as usize, false);
    canvas.fill_rect(0, 0, width as i32, height as i32, [0x09, 0x0a, 0x0f, 0xaa]);
    let cw = width as i32;
    let ch = height as i32;
    if cw < 160 || ch < 120 {
        return (canvas.data, Vec::new());
    }

    let scale = effective_card_scale(width, height, dpi_scale);
    let fit_limit = ((cw as f32 / 660.0).min(ch as f32 / 480.0)).max(0.5);
    let s = scale.min(fit_limit).clamp(1.0, 3.0);
    let px = |base: f32| -> i32 { (base * s).round().max(1.0) as i32 };
    let title_scale = (1.5 * s).round().clamp(1.0, 4.0) as i32;
    let text_scale = s.round().clamp(1.0, 3.0) as i32;

    let all_rows = config.cheatsheet_entries();
    let filtered_rows = if hold_mode {
        all_rows.clone()
    } else {
        config.filtered_cheatsheet_entries(query)
    };
    let pad_x = px(26.0);
    let row_h = 8 * text_scale + px(10.0);
    let border_t = px(2.0);
    let accent_h = px(4.0);
    let accent = Accent::Blue.rgba();

    let mode_badge = format!("MODE: {}", config.style.label());
    let badge_w = text_width(&mode_badge, text_scale);
    let header_w = text_width("HOTKEY CHEATSHEET", title_scale) + badge_w + px(24.0);
    let sub = if hold_mode {
        "Release escape key to hide  |  Press key while held to trigger"
    } else {
        "Type to filter  |  Up/Down + Enter to run  |  Esc clears or closes"
    };
    let sub_w = text_width(sub, text_scale);
    let max_left = all_rows
        .iter()
        .map(|e| text_width(&e.label, text_scale))
        .max()
        .unwrap_or(px(140.0));
    let max_right = all_rows
        .iter()
        .map(|e| text_width(&e.shortcut, text_scale))
        .max()
        .unwrap_or(px(180.0));
    let col_gap = px(28.0);
    let max_panel_w = (cw - px(32.0)).clamp(200.min(cw - 8), px(820.0));
    let content_w = (max_left + col_gap + max_right).max(sub_w).max(header_w);
    let panel_w = (content_w + pad_x * 2).clamp(px(380.0).min(max_panel_w), max_panel_w);

    let show_search = !hold_mode && ch >= px(200.0);
    let search_h = if show_search {
        8 * text_scale + px(14.0)
    } else {
        0
    };
    let btn_h = 8 * text_scale + px(14.0);
    let show_buttons = !hold_mode && ch >= px(240.0);
    let mut panel_h = px(22.0) + 8 * title_scale + px(8.0) + 8 * text_scale + px(16.0);
    if show_search {
        panel_h += search_h + px(10.0);
    }
    panel_h += all_rows.len() as i32 * row_h + px(10.0);
    if show_buttons {
        panel_h += btn_h + px(18.0);
    } else {
        panel_h += px(14.0);
    }
    panel_h = panel_h.min(ch - px(20.0)).max(100);

    let panel_x = (cw - panel_w) / 2;
    let panel_y = (ch - panel_h) / 2;

    canvas.fill_rect(
        panel_x + px(4.0),
        panel_y + px(4.0),
        panel_w,
        panel_h,
        [0x00, 0x00, 0x00, 0x99],
    );
    canvas.fill_rect(panel_x, panel_y, panel_w, panel_h, CARD_BG);
    canvas.stroke_rect(panel_x, panel_y, panel_w, panel_h, border_t, CARD_BORDER);
    canvas.fill_rect(
        panel_x + border_t,
        panel_y + border_t,
        panel_w - border_t * 2,
        accent_h,
        accent,
    );

    let mut y = panel_y + px(18.0);
    draw_text(&mut canvas, panel_x + pad_x, y, "HOTKEY CHEATSHEET", title_scale, TEXT_PRIMARY);
    if panel_w > pad_x * 2 + text_width("HOTKEY CHEATSHEET", title_scale) + badge_w + px(16.0) {
        draw_text(
            &mut canvas,
            panel_x + panel_w - pad_x - badge_w,
            y + (8 * title_scale - 8 * text_scale).max(0) / 2,
            &mode_badge,
            text_scale,
            accent,
        );
    }
    y += 8 * title_scale + px(8.0);
    let max_sub_chars = ((panel_w - pad_x * 2).max(16) / (8 * text_scale).max(1)) as usize;
    let sub_clipped: String = sub.chars().take(max_sub_chars).collect();
    draw_text(&mut canvas, panel_x + pad_x, y, &sub_clipped, text_scale, TEXT_MUTED);
    y += 8 * text_scale + px(10.0);

    if show_search {
        let box_x = panel_x + pad_x - px(4.0);
        let box_w = panel_w - pad_x * 2 + px(8.0);
        let box_border = if query.is_empty() {
            CARD_BORDER
        } else {
            accent
        };
        canvas.fill_rect(box_x, y, box_w, search_h, [0x14, 0x16, 0x1f, 0xff]);
        canvas.stroke_rect(box_x, y, box_w, search_h, px(1.5), box_border);
        let sy = y + (search_h - 8 * text_scale) / 2;
        let count_text = format!("{}/{}", filtered_rows.len(), all_rows.len());
        let count_w = text_width(&count_text, text_scale);
        let count_color = if filtered_rows.is_empty() {
            Accent::Amber.rgba()
        } else {
            TEXT_MUTED
        };
        draw_text(
            &mut canvas,
            box_x + box_w - px(10.0) - count_w,
            sy,
            &count_text,
            text_scale,
            count_color,
        );
        let max_q_px = (box_w - px(24.0) - count_w).max(40);
        let max_q_chars = (max_q_px / (8 * text_scale)).max(6) as usize;
        if query.is_empty() {
            let placeholder: String = "/ Type to filter shortcuts..."
                .chars()
                .take(max_q_chars)
                .collect();
            draw_text(&mut canvas, box_x + px(10.0), sy, &placeholder, text_scale, TEXT_MUTED);
        } else {
            let shown = format!("/ {query}_");
            let clipped = if shown.chars().count() > max_q_chars {
                let tail: String = shown
                    .chars()
                    .rev()
                    .take(max_q_chars.saturating_sub(2))
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                format!("..{tail}")
            } else {
                shown
            };
            draw_text(&mut canvas, box_x + px(10.0), sy, &clipped, text_scale, TEXT_PRIMARY);
        }
        y += search_h + px(10.0);
    } else {
        canvas.fill_rect(panel_x + pad_x, y, panel_w - pad_x * 2, px(1.0), CARD_BORDER);
        y += px(10.0);
    }

    let bottom_limit = if show_buttons {
        panel_y + panel_h - btn_h - px(18.0)
    } else {
        panel_y + panel_h - px(10.0)
    };
    let mut hits = Vec::new();
    let clamped_selected = if filtered_rows.is_empty() {
        0
    } else {
        selected.min(filtered_rows.len() - 1)
    };
    if filtered_rows.is_empty() {
        if y + row_h <= bottom_limit {
            draw_text(
                &mut canvas,
                panel_x + pad_x,
                y + px(6.0),
                "No shortcuts match filter  (press Esc or Backspace to clear)",
                text_scale,
                TEXT_MUTED,
            );
        }
    } else {
        for (idx, entry) in filtered_rows.iter().enumerate() {
            if y + row_h > bottom_limit {
                break;
            }
            let row_x = panel_x + pad_x - px(6.0);
            let row_w = panel_w - pad_x * 2 + px(12.0);
            let hit_idx = entry.action.map(|_| hits.len());
            let is_hovered = hit_idx.is_some() && hovered == hit_idx;
            let is_pressed = hit_idx.is_some() && pressed == hit_idx;
            let is_selected = !hold_mode && idx == clamped_selected;
            let bg = if is_pressed {
                blend_rgb(CARD_BG, accent, 42, 100)
            } else if is_hovered {
                blend_rgb(CARD_BG, accent, 34, 100)
            } else if is_selected {
                blend_rgb(CARD_BG, accent, 24, 100)
            } else if idx % 2 == 0 {
                [0x26, 0x29, 0x36, 0xc8]
            } else {
                [0, 0, 0, 0]
            };
            if bg[3] != 0 {
                canvas.fill_rect(row_x, y - px(2.0), row_w, row_h - px(2.0), bg);
            }
            if is_selected {
                canvas.fill_rect(row_x, y - px(2.0), px(3.0), row_h - px(2.0), accent);
            }
            let ty = y + (row_h - 8 * text_scale) / 2 - px(1.0);
            let label_fg = if is_selected || is_hovered {
                TEXT_PRIMARY
            } else {
                TEXT_SECONDARY
            };
            let char_w = (8 * text_scale).max(1);
            let right_edge = panel_x + panel_w - pad_x;
            let avail_row_w = (right_edge - (panel_x + pad_x)).max(char_w * 4);
            let kw = text_width(&entry.shortcut, text_scale);
            let max_shortcut_w = (avail_row_w * 55 / 100).max(char_w * 4);
            let drawn_shortcut: String = if kw > max_shortcut_w {
                entry
                    .shortcut
                    .chars()
                    .take((max_shortcut_w / char_w).max(1) as usize)
                    .collect()
            } else {
                entry.shortcut.clone()
            };
            let drawn_kw = text_width(&drawn_shortcut, text_scale);
            let kx = (right_edge - drawn_kw).max(panel_x + pad_x);
            let max_label_w = (kx - px(10.0) - (panel_x + pad_x)).max(char_w);
            let drawn_label: String = entry
                .label
                .chars()
                .take((max_label_w / char_w).max(1) as usize)
                .collect();
            draw_text(&mut canvas, panel_x + pad_x, ty, &drawn_label, text_scale, label_fg);
            draw_text(&mut canvas, kx, ty, &drawn_shortcut, text_scale, TEXT_PRIMARY);
            if let Some(action) = entry.action {
                hits.push(ButtonHit {
                    x: row_x,
                    y: y - px(2.0),
                    width: row_w,
                    height: row_h - px(2.0),
                    action: CardAction::RunHotkey(action),
                });
            }
            y += row_h;
        }
    }

    if show_buttons {
        let mut buttons = vec![CardButton {
            label: "DISPLAY SWITCHER".into(),
            action: CardAction::ToggleSwitcher,
            primary: true,
        }];
        if !config.reserved_key_bindings().is_empty() {
            buttons.push(CardButton {
                label: "SEND RESERVED KEY".into(),
                action: CardAction::ToggleSendKeys,
                primary: false,
            });
        }
        buttons.push(CardButton {
            label: "CLOSE (ESC)".into(),
            action: CardAction::CloseOverlay,
            primary: false,
        });
        let btn_y = panel_y + panel_h - btn_h - px(14.0);
        draw_button_row(
            &mut canvas,
            &buttons,
            panel_x,
            panel_w,
            btn_y,
            btn_h,
            text_scale,
            px(16.0),
            px(12.0),
            px(1.5),
            accent,
            hovered,
            pressed,
            &mut hits,
        );
    }
    (canvas.data, hits)
}

/// Render the interactive DPI-aware "Send Reserved Key to Remote" submenu modal (launched from the
/// hotkey cheatsheet), listing every individual locally reserved binding with live filtering and
/// smooth scrolling so any intercepted shortcut can be sent directly to the remote host.
#[allow(clippy::too_many_arguments)]
pub fn render_send_keys_rgba(
    width: u32,
    height: u32,
    config: &HotkeyConfig,
    query: &str,
    selected: usize,
    hovered: Option<usize>,
    pressed: Option<usize>,
    dpi_scale: f32,
) -> (Vec<u8>, Vec<ButtonHit>) {
    let mut canvas = PixelBuf::new(width as usize, height as usize, false);
    canvas.fill_rect(0, 0, width as i32, height as i32, [0x09, 0x0a, 0x0f, 0xaa]);
    let cw = width as i32;
    let ch = height as i32;
    if cw < 160 || ch < 120 {
        return (canvas.data, Vec::new());
    }

    let scale = effective_card_scale(width, height, dpi_scale);
    let fit_limit = ((cw as f32 / 660.0).min(ch as f32 / 480.0)).max(0.5);
    let s = scale.min(fit_limit).clamp(1.0, 3.0);
    let px = |base: f32| -> i32 { (base * s).round().max(1.0) as i32 };
    let title_scale = (1.5 * s).round().clamp(1.0, 4.0) as i32;
    let text_scale = s.round().clamp(1.0, 3.0) as i32;

    let all_rows = config.reserved_key_bindings();
    let filtered_rows = config.filtered_reserved_key_bindings(query);
    let pad_x = px(26.0);
    let row_h = 8 * text_scale + px(10.0);
    let border_t = px(2.0);
    let accent_h = px(4.0);
    let accent = Accent::Blue.rgba();

    let mode_badge = format!("MODE: {}", config.style.label());
    let badge_w = text_width(&mode_badge, text_scale);
    let header_w = text_width("SEND RESERVED KEY", title_scale) + badge_w + px(24.0);
    let sub = "Type to filter  |  Up/Down + Enter or Click to send to remote  |  Esc closes";
    let sub_w = text_width(sub, text_scale);
    let max_left = all_rows
        .iter()
        .map(|e| text_width(&e.label, text_scale))
        .max()
        .unwrap_or(px(180.0));
    let max_right = all_rows
        .iter()
        .map(|e| text_width(&e.reserved_by, text_scale))
        .max()
        .unwrap_or(px(180.0));
    let col_gap = px(28.0);
    let scrollbar_reserve = px(14.0);
    let max_panel_w = (cw - px(32.0)).clamp(200.min(cw - 8), px(820.0));
    let content_w = (max_left + col_gap + max_right + scrollbar_reserve)
        .max(sub_w)
        .max(header_w);
    let panel_w = (content_w + pad_x * 2).clamp(px(420.0).min(max_panel_w), max_panel_w);

    let show_search = ch >= px(200.0);
    let search_h = if show_search {
        8 * text_scale + px(14.0)
    } else {
        0
    };
    let btn_h = 8 * text_scale + px(14.0);
    let show_buttons = ch >= px(240.0);
    let desired_rows = all_rows.len().clamp(1, 12) as i32;
    let mut panel_h = px(22.0) + 8 * title_scale + px(8.0) + 8 * text_scale + px(16.0);
    if show_search {
        panel_h += search_h + px(10.0);
    }
    panel_h += desired_rows * row_h + px(10.0);
    if show_buttons {
        panel_h += btn_h + px(18.0);
    } else {
        panel_h += px(14.0);
    }
    panel_h = panel_h.min(ch - px(20.0)).max(100);

    let panel_x = (cw - panel_w) / 2;
    let panel_y = (ch - panel_h) / 2;

    canvas.fill_rect(
        panel_x + px(4.0),
        panel_y + px(4.0),
        panel_w,
        panel_h,
        [0x00, 0x00, 0x00, 0x99],
    );
    canvas.fill_rect(panel_x, panel_y, panel_w, panel_h, CARD_BG);
    canvas.stroke_rect(panel_x, panel_y, panel_w, panel_h, border_t, CARD_BORDER);
    canvas.fill_rect(
        panel_x + border_t,
        panel_y + border_t,
        panel_w - border_t * 2,
        accent_h,
        accent,
    );

    let mut y = panel_y + px(18.0);
    draw_text(
        &mut canvas,
        panel_x + pad_x,
        y,
        "SEND RESERVED KEY",
        title_scale,
        TEXT_PRIMARY,
    );
    if panel_w > pad_x * 2 + text_width("SEND RESERVED KEY", title_scale) + badge_w + px(16.0) {
        draw_text(
            &mut canvas,
            panel_x + panel_w - pad_x - badge_w,
            y + (8 * title_scale - 8 * text_scale).max(0) / 2,
            &mode_badge,
            text_scale,
            accent,
        );
    }
    y += 8 * title_scale + px(8.0);
    let max_sub_chars = ((panel_w - pad_x * 2).max(16) / (8 * text_scale).max(1)) as usize;
    let sub_clipped: String = sub.chars().take(max_sub_chars).collect();
    draw_text(
        &mut canvas,
        panel_x + pad_x,
        y,
        &sub_clipped,
        text_scale,
        TEXT_MUTED,
    );
    y += 8 * text_scale + px(10.0);

    let bottom_limit = if show_buttons {
        panel_y + panel_h - btn_h - px(18.0)
    } else {
        panel_y + panel_h - px(10.0)
    };
    let list_y_start = if show_search {
        y + search_h + px(10.0)
    } else {
        y + px(10.0)
    };
    let visible_rows = ((bottom_limit - list_y_start) / row_h).max(1) as usize;
    let clamped_selected = if filtered_rows.is_empty() {
        0
    } else {
        selected.min(filtered_rows.len() - 1)
    };
    let scroll_top = if filtered_rows.len() <= visible_rows {
        0
    } else {
        let half = visible_rows / 2;
        clamped_selected
            .saturating_sub(half)
            .min(filtered_rows.len() - visible_rows)
    };
    let scroll_end = (scroll_top + visible_rows).min(filtered_rows.len());

    if show_search {
        let box_x = panel_x + pad_x - px(4.0);
        let box_w = panel_w - pad_x * 2 + px(8.0);
        let box_border = if query.is_empty() {
            CARD_BORDER
        } else {
            accent
        };
        canvas.fill_rect(box_x, y, box_w, search_h, [0x14, 0x16, 0x1f, 0xff]);
        canvas.stroke_rect(box_x, y, box_w, search_h, px(1.5), box_border);
        let sy = y + (search_h - 8 * text_scale) / 2;
        let count_text = if filtered_rows.len() > visible_rows {
            format!("{}-{}/{}", scroll_top + 1, scroll_end, filtered_rows.len())
        } else {
            format!("{}/{}", filtered_rows.len(), all_rows.len())
        };
        let count_w = text_width(&count_text, text_scale);
        let count_color = if filtered_rows.is_empty() {
            Accent::Amber.rgba()
        } else {
            TEXT_MUTED
        };
        draw_text(
            &mut canvas,
            box_x + box_w - px(10.0) - count_w,
            sy,
            &count_text,
            text_scale,
            count_color,
        );
        let max_q_px = (box_w - px(24.0) - count_w).max(40);
        let max_q_chars = (max_q_px / (8 * text_scale)).max(6) as usize;
        if query.is_empty() {
            let placeholder: String = "/ Filter reserved keys (e.g. f5, q, /, tab, grab)..."
                .chars()
                .take(max_q_chars)
                .collect();
            draw_text(
                &mut canvas,
                box_x + px(10.0),
                sy,
                &placeholder,
                text_scale,
                TEXT_MUTED,
            );
        } else {
            let shown = format!("/ {query}_");
            let clipped = if shown.chars().count() > max_q_chars {
                let tail: String = shown
                    .chars()
                    .rev()
                    .take(max_q_chars.saturating_sub(2))
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                format!("..{tail}")
            } else {
                shown
            };
            draw_text(
                &mut canvas,
                box_x + px(10.0),
                sy,
                &clipped,
                text_scale,
                TEXT_PRIMARY,
            );
        }
        y += search_h + px(10.0);
    } else {
        canvas.fill_rect(panel_x + pad_x, y, panel_w - pad_x * 2, px(1.0), CARD_BORDER);
        y += px(10.0);
    }

    let mut hits = Vec::new();
    let has_scrollbar = filtered_rows.len() > visible_rows;
    let right_gutter = if has_scrollbar { scrollbar_reserve } else { 0 };
    if filtered_rows.is_empty() {
        if y + row_h <= bottom_limit {
            draw_text(
                &mut canvas,
                panel_x + pad_x,
                y + px(6.0),
                "No reserved keys match filter  (press Esc or Backspace to clear)",
                text_scale,
                TEXT_MUTED,
            );
        }
    } else {
        let list_top_y = y;
        for (abs_idx, entry) in filtered_rows[scroll_top..scroll_end]
            .iter()
            .enumerate()
            .map(|(i, e)| (scroll_top + i, e))
        {
            if y + row_h > bottom_limit {
                break;
            }
            let row_x = panel_x + pad_x - px(6.0);
            let row_w = panel_w - pad_x * 2 + px(12.0) - right_gutter;
            let hit_idx = hits.len();
            let is_hovered = hovered == Some(hit_idx);
            let is_pressed = pressed == Some(hit_idx);
            let is_selected = abs_idx == clamped_selected;
            let bg = if is_pressed {
                blend_rgb(CARD_BG, accent, 42, 100)
            } else if is_hovered {
                blend_rgb(CARD_BG, accent, 34, 100)
            } else if is_selected {
                blend_rgb(CARD_BG, accent, 24, 100)
            } else if abs_idx % 2 == 0 {
                [0x26, 0x29, 0x36, 0xc8]
            } else {
                [0, 0, 0, 0]
            };
            if bg[3] != 0 {
                canvas.fill_rect(row_x, y - px(2.0), row_w, row_h - px(2.0), bg);
            }
            if is_selected {
                canvas.fill_rect(row_x, y - px(2.0), px(3.0), row_h - px(2.0), accent);
            }
            let ty = y + (row_h - 8 * text_scale) / 2 - px(1.0);
            let char_w = (8 * text_scale).max(1);
            let right_edge = panel_x + panel_w - pad_x - right_gutter;
            let avail_row_w = (right_edge - (panel_x + pad_x)).max(char_w * 4);
            let rw = text_width(&entry.reserved_by, text_scale);
            let max_right_w = (avail_row_w * 50 / 100).max(char_w * 4);
            let drawn_right: String = if rw > max_right_w {
                entry
                    .reserved_by
                    .chars()
                    .take((max_right_w / char_w).max(1) as usize)
                    .collect()
            } else {
                entry.reserved_by.clone()
            };
            let drawn_rw = text_width(&drawn_right, text_scale);
            let rx = (right_edge - drawn_rw).max(panel_x + pad_x);
            let max_left_w = (rx - px(10.0) - (panel_x + pad_x)).max(char_w);
            let drawn_left: String = entry
                .label
                .chars()
                .take((max_left_w / char_w).max(1) as usize)
                .collect();
            draw_text(
                &mut canvas,
                panel_x + pad_x,
                ty,
                &drawn_left,
                text_scale,
                TEXT_PRIMARY,
            );
            let rfg = if is_selected || is_hovered {
                TEXT_SECONDARY
            } else {
                TEXT_MUTED
            };
            draw_text(&mut canvas, rx, ty, &drawn_right, text_scale, rfg);
            hits.push(ButtonHit {
                x: row_x,
                y: y - px(2.0),
                width: row_w,
                height: row_h - px(2.0),
                action: CardAction::SendRemoteKeys {
                    label: entry.label.clone(),
                    keysyms: entry.keysyms.clone(),
                },
            });
            y += row_h;
        }
        if has_scrollbar {
            let track_h = (y - list_top_y - px(2.0)).max(px(16.0));
            let track_x = panel_x + panel_w - pad_x - px(4.0);
            let track_w = px(4.0);
            canvas.fill_rect(track_x, list_top_y - px(2.0), track_w, track_h, [0x14, 0x16, 0x1f, 0xff]);
            let thumb_h = ((track_h as usize * visible_rows) / filtered_rows.len())
                .max(px(14.0) as usize) as i32;
            let max_scroll = (filtered_rows.len() - visible_rows).max(1);
            let thumb_y = list_top_y - px(2.0)
                + ((track_h - thumb_h) as usize * scroll_top / max_scroll) as i32;
            canvas.fill_rect(track_x, thumb_y, track_w, thumb_h, accent);
        }
    }

    if show_buttons {
        let buttons = [
            CardButton {
                label: "HOTKEYS".into(),
                action: CardAction::ToggleCheatsheet,
                primary: false,
            },
            CardButton {
                label: "CLOSE (ESC)".into(),
                action: CardAction::CloseOverlay,
                primary: false,
            },
        ];
        let btn_y = panel_y + panel_h - btn_h - px(14.0);
        draw_button_row(
            &mut canvas,
            &buttons,
            panel_x,
            panel_w,
            btn_y,
            btn_h,
            text_scale,
            px(16.0),
            px(12.0),
            px(1.5),
            accent,
            hovered,
            pressed,
            &mut hits,
        );
    }
    (canvas.data, hits)
}

/// Render the interactive DPI-aware spatial Display & Application Switcher modal over a dimmed
/// translucent backdrop, showing all host monitors in their relative layout, open host
/// applications, Full Layout, Fullscreen, Input Grab, and Hotkeys controls.
#[allow(clippy::too_many_arguments)]
pub fn render_switcher_rgba(
    width: u32,
    height: u32,
    monitors: &[Source],
    apps: &[String],
    active_selection: &Selection,
    selected_idx: usize,
    fullscreen: bool,
    input_grabbed: bool,
    clipboard_direction: ClipboardDirection,
    clipboard_can_send: bool,
    mic_live: bool,
    mic_can_send: bool,
    webcam_live: bool,
    webcam_can_send: bool,
    hovered: Option<usize>,
    pressed: Option<usize>,
    dpi_scale: f32,
) -> (Vec<u8>, Vec<ButtonHit>) {
    let mut canvas = PixelBuf::new(width as usize, height as usize, false);
    canvas.fill_rect(0, 0, width as i32, height as i32, [0x09, 0x0a, 0x0f, 0xb0]);
    let cw = width as i32;
    let ch = height as i32;
    if cw < 180 || ch < 140 {
        return (canvas.data, Vec::new());
    }

    let scale = effective_card_scale(width, height, dpi_scale);
    let fit_limit = ((cw as f32 / 720.0).min(ch as f32 / 480.0)).max(0.5);
    let s = scale.min(fit_limit).clamp(1.0, 3.0);
    let px = |base: f32| -> i32 { (base * s).round().max(1.0) as i32 };
    let title_scale = (1.5 * s).round().clamp(1.0, 4.0) as i32;
    let text_scale = s.round().clamp(1.0, 3.0) as i32;

    let pad_x = px(26.0);
    let border_t = px(2.0);
    let accent_h = px(4.0);
    let accent = Accent::Blue.rgba();
    let btn_h = 8 * text_scale + px(14.0);
    let app_chip_h = 8 * text_scale + px(12.0);
    let show_apps = !apps.is_empty() && ch >= px(240.0);
    let apps_section_h = if show_apps {
        8 * text_scale + px(8.0) + app_chip_h + px(14.0)
    } else {
        0
    };
    let show_clipboard = ch >= px(220.0);
    let clipboard_section_h = if show_clipboard {
        8 * text_scale + px(8.0) + btn_h + px(12.0)
    } else {
        0
    };

    let panel_w = (cw - px(40.0)).clamp(220.min(cw - 8), px(760.0));
    let map_h = px(170.0)
        .min((ch - px(190.0) - apps_section_h - clipboard_section_h).max(px(68.0)));
    let panel_h = (px(20.0)
        + 8 * title_scale
        + px(8.0)
        + 8 * text_scale
        + px(18.0)
        + map_h
        + apps_section_h
        + clipboard_section_h
        + px(20.0)
        + btn_h
        + px(18.0))
    .min(ch - px(20.0))
    .max(140);
    let panel_x = (cw - panel_w) / 2;
    let panel_y = (ch - panel_h) / 2;

    canvas.fill_rect(
        panel_x + px(4.0),
        panel_y + px(4.0),
        panel_w,
        panel_h,
        [0x00, 0x00, 0x00, 0x99],
    );
    canvas.fill_rect(panel_x, panel_y, panel_w, panel_h, CARD_BG);
    canvas.stroke_rect(panel_x, panel_y, panel_w, panel_h, border_t, CARD_BORDER);
    canvas.fill_rect(
        panel_x + border_t,
        panel_y + border_t,
        panel_w - border_t * 2,
        accent_h,
        accent,
    );

    let mut y = panel_y + px(18.0);
    let header = if show_apps {
        "SOURCE SWITCHER"
    } else {
        "DISPLAY SWITCHER"
    };
    draw_text(&mut canvas, panel_x + pad_x, y, header, title_scale, TEXT_PRIMARY);
    let esc_hint = "[ESC] CLOSE";
    let esc_w = text_width(esc_hint, text_scale);
    draw_text(
        &mut canvas,
        panel_x + panel_w - pad_x - esc_w,
        y + (8 * title_scale - 8 * text_scale).max(0) / 2,
        esc_hint,
        text_scale,
        TEXT_MUTED,
    );
    y += 8 * title_scale + px(6.0);
    let sub = if show_apps {
        "Click a display or app, press 1-9 / 0 (Full Layout), or arrows + Enter"
    } else {
        "Click a display, press 1-9 / 0 (Full Layout), or arrows + Enter"
    };
    let max_sub_chars = ((panel_w - pad_x * 2).max(16) / (8 * text_scale).max(1)) as usize;
    let sub_clipped: String = sub.chars().take(max_sub_chars).collect();
    draw_text(&mut canvas, panel_x + pad_x, y, &sub_clipped, text_scale, TEXT_MUTED);
    y += 8 * text_scale + px(14.0);

    // Spatial mini-map container
    let map_x = panel_x + pad_x;
    let map_w = panel_w - pad_x * 2;
    let actual_map_h = (panel_y + panel_h - btn_h - apps_section_h - clipboard_section_h - px(32.0) - y)
        .max(px(64.0));
    canvas.fill_rect(map_x, y, map_w, actual_map_h, [0x14, 0x16, 0x1d, 0xff]);
    canvas.stroke_rect(map_x, y, map_w, actual_map_h, px(1.0), CARD_BORDER);

    let mut hits = Vec::new();
    if monitors.is_empty() {
        let msg = "No monitors reported by host";
        draw_text(
            &mut canvas,
            map_x + (map_w - text_width(msg, text_scale)) / 2,
            y + (actual_map_h - 8 * text_scale) / 2,
            msg,
            text_scale,
            TEXT_SECONDARY,
        );
    } else {
        let min_x = monitors.iter().map(|m| m.x).min().unwrap_or(0) as f32;
        let min_y = monitors.iter().map(|m| m.y).min().unwrap_or(0) as f32;
        let max_x = monitors
            .iter()
            .map(|m| i64::from(m.x) + i64::from(m.width))
            .max()
            .unwrap_or(1) as f32;
        let max_y = monitors
            .iter()
            .map(|m| i64::from(m.y) + i64::from(m.height))
            .max()
            .unwrap_or(1) as f32;
        let total_w = (max_x - min_x).max(1.0);
        let total_h = (max_y - min_y).max(1.0);
        let inner_pad = px(14.0);
        let avail_w = (map_w - inner_pad * 2).max(1) as f32;
        let avail_h = (actual_map_h - inner_pad * 2).max(1) as f32;
        let fit = (avail_w / total_w).min(avail_h / total_h);
        let ox = map_x as f32 + (map_w as f32 - total_w * fit) / 2.0;
        let oy = y as f32 + (actual_map_h as f32 - total_h * fit) / 2.0;
        let tile_gap = px(3.0);

        for (i, m) in monitors.iter().enumerate() {
            let tx = (ox + (m.x as f32 - min_x) * fit).round() as i32 + tile_gap;
            let ty = (oy + (m.y as f32 - min_y) * fit).round() as i32 + tile_gap;
            let tw = ((m.width as f32 * fit).round() as i32 - tile_gap * 2).max(px(40.0));
            let th = ((m.height as f32 * fit).round() as i32 - tile_gap * 2).max(px(32.0));

            let hit_idx = hits.len();
            let is_active = matches!(active_selection, Selection::Screen(name) if name == &m.title);
            let is_selected = selected_idx == i;
            let is_hovered = hovered == Some(hit_idx);
            let is_pressed = pressed == Some(hit_idx);

            let (fill, border) = if is_pressed {
                (blend_rgb(CARD_BG, accent, 28, 100), accent)
            } else if is_hovered {
                (
                    blend_rgb(CARD_BG, accent, 48, 100),
                    blend_rgb(accent, TEXT_PRIMARY, 35, 100),
                )
            } else if is_active {
                (blend_rgb(CARD_BG, accent, 30, 100), accent)
            } else if is_selected {
                ([0x2d, 0x31, 0x42, 0xff], blend_rgb(CARD_BORDER, accent, 60, 100))
            } else {
                ([0x23, 0x26, 0x33, 0xff], CARD_BORDER)
            };

            canvas.fill_rect(tx, ty, tw, th, fill);
            canvas.stroke_rect(
                tx,
                ty,
                tw,
                th,
                if is_active || is_selected || is_hovered {
                    px(2.0)
                } else {
                    px(1.0)
                },
                border,
            );

            let line1 = format!("[{}] {}", i + 1, m.title);
            let line2 = format!("{}x{}", m.width, m.height);
            let line3 = if is_active { "ACTIVE" } else { "" };
            let block_h = 8 * text_scale * (if is_active { 3 } else { 2 })
                + px(6.0) * (if is_active { 2 } else { 1 });
            let mut ly = ty + (th - block_h).max(px(6.0)) / 2;
            let l1_w = text_width(&line1, text_scale);
            if l1_w + px(8.0) <= tw {
                draw_text(&mut canvas, tx + (tw - l1_w) / 2, ly, &line1, text_scale, TEXT_PRIMARY);
            } else {
                let short = format!("[{}]", i + 1);
                draw_text(
                    &mut canvas,
                    tx + (tw - text_width(&short, text_scale)) / 2,
                    ly,
                    &short,
                    text_scale,
                    TEXT_PRIMARY,
                );
            }
            ly += 8 * text_scale + px(6.0);
            let l2_w = text_width(&line2, text_scale);
            if l2_w + px(8.0) <= tw && ly + 8 * text_scale <= ty + th - px(4.0) {
                draw_text(&mut canvas, tx + (tw - l2_w) / 2, ly, &line2, text_scale, TEXT_SECONDARY);
                ly += 8 * text_scale + px(6.0);
            }
            if !line3.is_empty() && ly + 8 * text_scale <= ty + th - px(4.0) {
                let l3_w = text_width(line3, text_scale);
                if l3_w + px(8.0) <= tw {
                    draw_text(&mut canvas, tx + (tw - l3_w) / 2, ly, line3, text_scale, accent);
                }
            }

            hits.push(ButtonHit {
                x: tx,
                y: ty,
                width: tw,
                height: th,
                action: CardAction::SwitchSelection(Selection::Screen(m.title.clone())),
            });
        }
    }

    // Bottom action row: Full Layout, Fullscreen, Grab, Hotkeys
    let is_layout = matches!(active_selection, Selection::Layout);
    let layout_selected = selected_idx == monitors.len();
    let buttons = [
        CardButton {
            label: if is_layout {
                "[0] FULL LAYOUT *".into()
            } else {
                "[0] FULL LAYOUT".into()
            },
            action: CardAction::SwitchSelection(Selection::Layout),
            primary: is_layout || layout_selected,
        },
        CardButton {
            label: if fullscreen {
                "[X] FULLSCREEN: ON".into()
            } else {
                "[X] FULLSCREEN: OFF".into()
            },
            action: CardAction::ToggleFullscreen,
            primary: false,
        },
        CardButton {
            label: if input_grabbed {
                "[Z] GRAB: ON".into()
            } else {
                "[Z] GRAB: OFF".into()
            },
            action: CardAction::ToggleGrab,
            primary: false,
        },
        CardButton {
            label: "[H] HOTKEYS".into(),
            action: CardAction::ToggleCheatsheet,
            primary: false,
        },
    ];
    let btn_y = panel_y + panel_h - btn_h - px(14.0);
    draw_button_row(
        &mut canvas,
        &buttons,
        panel_x,
        panel_w,
        btn_y,
        btn_h,
        text_scale,
        px(12.0),
        px(10.0),
        px(1.5),
        accent,
        hovered,
        pressed,
        &mut hits,
    );

    // Applications row between the display mini-map and footer buttons.
    if show_apps {
        let apps_y = y + actual_map_h + px(10.0);
        draw_text(&mut canvas, map_x, apps_y, "APPLICATIONS", text_scale, TEXT_MUTED);
        let chip_y = apps_y + 8 * text_scale + px(6.0);
        let chip_gap = px(8.0);
        let chip_pad_x = px(10.0);
        let mut cx = map_x;
        let max_right = map_x + map_w;
        for (app_idx, app) in apps.iter().enumerate() {
            let is_active =
                matches!(active_selection, Selection::App(sel) if sel.eq_ignore_ascii_case(app));
            let is_selected = selected_idx == monitors.len() + 1 + app_idx;
            let mut label = if app.chars().count() > 22 {
                let short: String = app.chars().take(19).collect();
                format!("{short}...")
            } else {
                app.clone()
            };
            if is_active {
                label.push_str(" *");
            }
            let cw_chip = (text_width(&label, text_scale) + chip_pad_x * 2).min(map_w);
            if cx + cw_chip > max_right {
                break;
            }
            let hit_idx = hits.len();
            let is_hovered = hovered == Some(hit_idx);
            let is_pressed = pressed == Some(hit_idx);
            let (fill, border, fg) = if is_pressed {
                (blend_rgb(CARD_BG, accent, 28, 100), accent, TEXT_PRIMARY)
            } else if is_hovered {
                (
                    blend_rgb(CARD_BG, accent, 48, 100),
                    blend_rgb(accent, TEXT_PRIMARY, 35, 100),
                    TEXT_PRIMARY,
                )
            } else if is_active || is_selected {
                (blend_rgb(CARD_BG, accent, 32, 100), accent, TEXT_PRIMARY)
            } else {
                ([0x23, 0x26, 0x33, 0xff], CARD_BORDER, TEXT_PRIMARY)
            };
            canvas.fill_rect(cx, chip_y, cw_chip, app_chip_h, fill);
            canvas.stroke_rect(
                cx,
                chip_y,
                cw_chip,
                app_chip_h,
                if is_active || is_selected || is_hovered {
                    px(1.5)
                } else {
                    px(1.0)
                },
                border,
            );
            let lx = cx + (cw_chip - text_width(&label, text_scale)).max(4) / 2;
            let ly = chip_y + (app_chip_h - 8 * text_scale) / 2 + i32::from(is_pressed);
            draw_text(&mut canvas, lx, ly, &label, text_scale, fg);
            hits.push(ButtonHit {
                x: cx,
                y: chip_y,
                width: cw_chip,
                height: app_chip_h,
                action: CardAction::SwitchSelection(Selection::App(app.clone())),
            });
            cx += cw_chip + chip_gap;
        }
    }

    // Dedicated clipboard & opt-in outbound (local->remote) privacy controls.
    if show_clipboard {
        let clip_y = y + actual_map_h + apps_section_h + px(10.0);
        let status_color = if mic_live || webcam_live {
            Accent::Coral.rgba()
        } else {
            match clipboard_direction {
                ClipboardDirection::TwoWay => Accent::Amber.rgba(),
                ClipboardDirection::RemoteToLocalOnly => TEXT_SECONDARY,
                ClipboardDirection::Disabled => TEXT_MUTED,
            }
        };
        let mic_status = if mic_live {
            "MIC: LIVE!"
        } else if mic_can_send {
            "MIC: OFF"
        } else {
            "MIC: UNAVAILABLE"
        };
        let cam_status = if webcam_live {
            "CAM: LIVE!"
        } else if webcam_can_send {
            "CAM: OFF"
        } else {
            "CAM: UNAVAILABLE"
        };
        let status_line = format!(
            "{}  |  {mic_status}  |  {cam_status}",
            clipboard_direction.status_label()
        );
        let max_status_chars = (map_w.max(16) / (8 * text_scale).max(1)) as usize;
        let status_clipped: String = status_line.chars().take(max_status_chars).collect();
        draw_text(
            &mut canvas,
            map_x,
            clip_y,
            &status_clipped,
            text_scale,
            status_color,
        );
        let clip_btn_y = clip_y + 8 * text_scale + px(6.0);
        let clip_accent = if mic_live || webcam_live {
            Accent::Coral.rgba()
        } else if clipboard_direction == ClipboardDirection::TwoWay {
            Accent::Amber.rgba()
        } else {
            accent
        };
        let clip_buttons = [
            CardButton {
                label: match clipboard_direction {
                    ClipboardDirection::TwoWay => "[C] CLIP: 2-WAY!".into(),
                    ClipboardDirection::RemoteToLocalOnly if clipboard_can_send => {
                        "[C] CLIP->HOST: OFF".into()
                    }
                    ClipboardDirection::RemoteToLocalOnly => "[C] CLIP: READ-ONLY".into(),
                    ClipboardDirection::Disabled => "[C] CLIP: OFF".into(),
                },
                action: CardAction::ToggleClipboardSend,
                primary: clipboard_direction == ClipboardDirection::TwoWay,
            },
            CardButton {
                label: "[V] SEND CLIP".into(),
                action: CardAction::SendClipboardOnce,
                primary: false,
            },
            CardButton {
                label: if mic_live {
                    "[U] MIC: LIVE!".into()
                } else if mic_can_send {
                    "[U] MIC: OFF".into()
                } else {
                    "[U] MIC: N/A".into()
                },
                action: CardAction::ToggleMic,
                primary: mic_live,
            },
            CardButton {
                label: if webcam_live {
                    "[W] CAM: LIVE!".into()
                } else if webcam_can_send {
                    "[W] CAM: OFF".into()
                } else {
                    "[W] CAM: N/A".into()
                },
                action: CardAction::ToggleWebcam,
                primary: webcam_live,
            },
        ];
        draw_button_row(
            &mut canvas,
            &clip_buttons,
            panel_x,
            panel_w,
            clip_btn_y,
            btn_h,
            text_scale,
            px(12.0),
            px(10.0),
            px(1.5),
            clip_accent,
            hovered,
            pressed,
            &mut hits,
        );
    }
    (canvas.data, hits)
}

#[allow(clippy::too_many_arguments)]
fn draw_button_row(
    canvas: &mut PixelBuf,
    buttons: &[CardButton],
    panel_x: i32,
    panel_w: i32,
    btn_y: i32,
    btn_h: i32,
    text_scale: i32,
    btn_pad_x: i32,
    btn_gap: i32,
    btn_border: i32,
    accent: [u8; 4],
    hovered: Option<usize>,
    pressed: Option<usize>,
    hits: &mut Vec<ButtonHit>,
) {
    let raw_widths: Vec<i32> = buttons
        .iter()
        .map(|b| text_width(&b.label, text_scale) + btn_pad_x * 2)
        .collect();
    let total_raw: i32 =
        raw_widths.iter().sum::<i32>() + btn_gap * (buttons.len().saturating_sub(1) as i32);
    let avail_w = (panel_w - btn_pad_x * 2).max(80);
    let total_w = total_raw.min(avail_w);
    let mut bx = panel_x + (panel_w - total_w) / 2;

    for (btn, &raw_w) in buttons.iter().zip(raw_widths.iter()) {
        let hit_idx = hits.len();
        let bw = if total_raw > avail_w && total_raw > 0 {
            (raw_w * avail_w / total_raw).max(48)
        } else {
            raw_w
        };
        let is_pressed = pressed == Some(hit_idx);
        let is_hovered = hovered == Some(hit_idx);
        let (fill, border, fg) = if btn.primary {
            let base_fill = blend_rgb(CARD_BG, accent, 35, 100);
            if is_pressed {
                (blend_rgb(CARD_BG, accent, 25, 100), accent, TEXT_PRIMARY)
            } else if is_hovered {
                (
                    blend_rgb(CARD_BG, accent, 55, 100),
                    blend_rgb(accent, TEXT_PRIMARY, 35, 100),
                    TEXT_PRIMARY,
                )
            } else {
                (base_fill, accent, TEXT_PRIMARY)
            }
        } else if is_pressed {
            ([0x22, 0x25, 0x32, 0xff], CARD_BORDER, TEXT_SECONDARY)
        } else if is_hovered {
            (
                [0x36, 0x3b, 0x4e, 0xff],
                blend_rgb(CARD_BORDER, TEXT_PRIMARY, 30, 100),
                TEXT_PRIMARY,
            )
        } else {
            ([0x29, 0x2d, 0x3c, 0xff], CARD_BORDER, TEXT_PRIMARY)
        };
        canvas.fill_rect(bx, btn_y, bw, btn_h, fill);
        canvas.stroke_rect(bx, btn_y, bw, btn_h, btn_border, border);
        let label_w = text_width(&btn.label, text_scale);
        if label_w + 4 <= bw {
            let lx = bx + (bw - label_w) / 2;
            let ly = btn_y + (btn_h - 8 * text_scale) / 2 + i32::from(is_pressed);
            draw_text(canvas, lx, ly, &btn.label, text_scale, fg);
        }
        hits.push(ButtonHit {
            x: bx,
            y: btn_y,
            width: bw,
            height: btn_h,
            action: btn.action.clone(),
        });
        bx += bw + btn_gap;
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

    fn fill_hatch(&mut self, scale: u32) {
        for y in 0..self.height {
            for x in 0..self.width {
                self.put_pixel(x as i32, y as i32, hatch_color(x, y, scale));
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
            let rgba = render_card_rgba(640, 360, &card, false, 1.0);
            assert_eq!(rgba.len(), 640 * 360 * 4);
            // Verify bright primary text pixels and accent pixels were actually rendered.
            let has_text = rgba.chunks_exact(4).any(|p| p == TEXT_PRIMARY);
            let has_accent = rgba.chunks_exact(4).any(|p| p == card.accent.rgba());
            assert!(has_text, "missing text pixels for {status:?}");
            assert!(has_accent, "missing accent pixels for {status:?}");
        }
    }

    #[test]
    fn hidpi_scale_increases_rendered_card_and_badge_pixel_footprint() {
        let card = StatusCard::from_status(&StreamStatus::WindowMinimized {
            id: 0x42,
            title: "Terminal".into(),
        })
        .unwrap();
        let lo = render_card_rgba(1920, 1080, &card, false, 1.0);
        let hi = render_card_rgba(1920, 1080, &card, false, 2.0);
        let lo_text = lo.chunks_exact(4).filter(|p| *p == TEXT_PRIMARY).count();
        let hi_text = hi.chunks_exact(4).filter(|p| *p == TEXT_PRIMARY).count();
        assert!(
            hi_text >= lo_text * 3,
            "2x HiDPI text should have ~4x pixel area (lo={lo_text}, hi={hi_text})"
        );

        let full_2x = render_mirror_badge_full_bgra(2);
        assert_eq!(full_2x.len(), (BADGE_FULL_W * 2 * BADGE_FULL_H * 2 * 4) as usize);
        let compact_3x = render_mirror_badge_compact_bgra(3);
        assert_eq!(
            compact_3x.len(),
            (BADGE_COMPACT_W * 3 * BADGE_COMPACT_H * 3 * 4) as usize
        );
    }

    #[test]
    fn mirror_guard_badges_and_hatch_tile_have_expected_pixels() {
        let full = render_mirror_badge_full_bgra(1);
        assert_eq!(full.len(), (BADGE_FULL_W * BADGE_FULL_H * 4) as usize);
        let text_bgra = [
            TEXT_PRIMARY[2],
            TEXT_PRIMARY[1],
            TEXT_PRIMARY[0],
            TEXT_PRIMARY[3],
        ];
        assert!(full.chunks_exact(4).any(|p| p == text_bgra));

        let compact = render_mirror_badge_compact_bgra(1);
        assert_eq!(compact.len(), (BADGE_COMPACT_W * BADGE_COMPACT_H * 4) as usize);
        assert!(compact.chunks_exact(4).any(|p| p == text_bgra));

        let tile = render_hatch_tile_bgra(1);
        assert_eq!(tile.len(), (HATCH_TILE_SIZE * HATCH_TILE_SIZE * 4) as usize);
        let dark_bgra = [BG_DARK[2], BG_DARK[1], BG_DARK[0], BG_DARK[3]];
        let stripe_bgra = [BG_STRIPE[2], BG_STRIPE[1], BG_STRIPE[0], BG_STRIPE[3]];
        assert!(tile.chunks_exact(4).any(|p| p == dark_bgra));
        assert!(tile.chunks_exact(4).any(|p| p == stripe_bgra));
    }

    #[test]
    fn transparent_floating_card_keeps_outer_corners_transparent() {
        let rgba = render_card_rgba(640, 360, &StatusCard::stalled(5), true, 1.0);
        // Top-left corner outside centered card must remain fully transparent.
        assert_eq!(&rgba[0..4], &[0, 0, 0, 0]);
        // Center card must contain opaque text pixels.
        assert!(rgba.chunks_exact(4).any(|p| p == TEXT_PRIMARY));
    }

    #[test]
    fn interactive_status_cards_return_non_overlapping_button_hits_and_hover_feedback() {
        let min_card = StatusCard::from_status(&StreamStatus::WindowMinimized {
            id: 0x42,
            title: "Editor".into(),
        })
        .unwrap();
        let (normal, hits) =
            render_card_rgba_interactive(1280, 720, &min_card, false, 1.0, None, None);
        assert_eq!(hits.len(), 2);
        assert_eq!(
            hits[0].action,
            CardAction::Host(HostAction::RestoreWindow {
                id: 0x42,
                maximize: false
            })
        );
        assert_eq!(
            hits[1].action,
            CardAction::Host(HostAction::RestoreWindow {
                id: 0x42,
                maximize: true
            })
        );
        assert!(hits[0].x + hits[0].width < hits[1].x, "buttons must not overlap");
        assert!(hits[0].contains(hits[0].x + 2, hits[0].y + 2));
        assert!(!hits[0].contains(hits[1].x + 2, hits[1].y + 2));

        let (hovered, _) =
            render_card_rgba_interactive(1280, 720, &min_card, false, 1.0, Some(0), None);
        let (pressed, _) =
            render_card_rgba_interactive(1280, 720, &min_card, false, 1.0, Some(0), Some(0));
        assert_ne!(normal, hovered, "hover must visually update button pixels");
        assert_ne!(hovered, pressed, "press must visually update button pixels");

        let sleep_card = StatusCard::from_status(&StreamStatus::DisplayAsleep).unwrap();
        let (_, sleep_hits) =
            render_card_rgba_interactive(1920, 1080, &sleep_card, false, 2.0, None, None);
        assert_eq!(sleep_hits.len(), 1);
        assert_eq!(sleep_hits[0].action, CardAction::Host(HostAction::WakeDisplay));

        let closed_card = StatusCard::from_status(&StreamStatus::WindowClosed { id: 0x99 }).unwrap();
        let (_, closed_hits) =
            render_card_rgba_interactive(800, 600, &closed_card, false, 1.0, None, None);
        assert_eq!(closed_hits.len(), 1);
        assert_eq!(closed_hits[0].action, CardAction::CloseViewer);
    }

    #[test]
    fn switcher_cheatsheet_and_top_banner_render_cleanly_at_hidpi() {
        let monitors = vec![
            Source {
                id: 1,
                title: "DP-0".into(),
                app: String::new(),
                kind: "screen".into(),
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
                parent: None,
                primary: true,
                refresh_hz: Some(60),
            },
            Source {
                id: 2,
                title: "DP-2".into(),
                app: String::new(),
                kind: "screen".into(),
                x: 3840,
                y: 0,
                width: 3840,
                height: 2160,
                parent: None,
                primary: false,
                refresh_hz: Some(60),
            },
        ];
        let apps = vec!["chromium".to_string(), "konsole".to_string()];
        let (sw_rgba, sw_hits) = render_switcher_rgba(
            1920,
            1080,
            &monitors,
            &apps,
            &Selection::Screen("DP-0".into()),
            0,
            false,
            true,
            ClipboardDirection::RemoteToLocalOnly,
            true,
            false,
            true,
            false,
            true,
            None,
            None,
            2.0,
        );
        // 2 monitor tiles + 4 footer buttons + 2 app chips + 4 outbound controls (2 clip + 1 mic + 1 cam) = 12 targets
        assert_eq!(sw_hits.len(), 12);
        assert_eq!(
            sw_hits[0].action,
            CardAction::SwitchSelection(Selection::Screen("DP-0".into()))
        );
        assert_eq!(
            sw_hits[1].action,
            CardAction::SwitchSelection(Selection::Screen("DP-2".into()))
        );
        assert_eq!(sw_hits[2].action, CardAction::SwitchSelection(Selection::Layout));
        assert_eq!(
            sw_hits[6].action,
            CardAction::SwitchSelection(Selection::App("chromium".into()))
        );
        assert_eq!(
            sw_hits[7].action,
            CardAction::SwitchSelection(Selection::App("konsole".into()))
        );
        assert_eq!(sw_hits[8].action, CardAction::ToggleClipboardSend);
        assert_eq!(sw_hits[9].action, CardAction::SendClipboardOnce);
        assert_eq!(sw_hits[10].action, CardAction::ToggleMic);
        assert_eq!(sw_hits[11].action, CardAction::ToggleWebcam);
        assert!(sw_hits[0].x + sw_hits[0].width <= sw_hits[1].x);
        assert!(sw_rgba.chunks_exact(4).any(|p| p == TEXT_PRIMARY));

        let (badge_rgba, badge_hits) = render_corner_badge_rgba(
            1920,
            1080,
            "CLIP: TWO-WAY  [CLICK TO STOP]",
            Accent::Amber,
            CardAction::ToggleClipboardSend,
            None,
            None,
            2.0,
        );
        assert_eq!(badge_hits.len(), 1);
        assert_eq!(badge_hits[0].action, CardAction::ToggleClipboardSend);
        assert_eq!(&badge_rgba[0..4], &[0, 0, 0, 0]);
        assert!(badge_rgba.chunks_exact(4).any(|p| p == TEXT_PRIMARY));

        // WaitingForApp card exposes Switch Source button that opens the shared switcher.
        let waiting = StatusCard::from_status(&StreamStatus::WaitingForApp {
            app: "Chromium".into(),
        })
        .unwrap();
        let (_, wait_hits) =
            render_card_rgba_interactive(1280, 720, &waiting, false, 1.0, None, None);
        assert_eq!(wait_hits[0].action, CardAction::ToggleSwitcher);

        let cfg = HotkeyConfig::default();
        let (cs_rgba, cs_hits) =
            render_cheatsheet_rgba(1920, 1080, &cfg, false, "", 0, None, None, 2.0);
        assert!(cs_rgba.chunks_exact(4).any(|p| p == TEXT_PRIMARY));
        assert!(
            cs_hits.iter().any(|h| h.action == CardAction::ToggleSwitcher)
                && cs_hits.iter().any(|h| h.action == CardAction::ToggleSendKeys)
                && cs_hits.iter().any(|h| h.action == CardAction::CloseOverlay)
        );
        let (_, filtered_hits) =
            render_cheatsheet_rgba(1920, 1080, &cfg, false, "mic", 0, None, None, 2.0);
        assert!(filtered_hits.iter().any(|h| h.action == CardAction::RunHotkey(HotkeyAction::ToggleMic)));
        assert_eq!(
            filtered_hits
                .iter()
                .filter(|h| matches!(h.action, CardAction::RunHotkey(_)))
                .count(),
            1
        );

        let (sk_rgba, sk_hits) =
            render_send_keys_rgba(1920, 1080, &cfg, "", 0, None, None, 2.0);
        assert!(sk_rgba.chunks_exact(4).any(|p| p == TEXT_PRIMARY));
        assert!(
            sk_hits.iter().any(|h| matches!(h.action, CardAction::SendRemoteKeys { .. }))
                && sk_hits.iter().any(|h| h.action == CardAction::ToggleCheatsheet)
                && sk_hits.iter().any(|h| h.action == CardAction::CloseOverlay)
        );
        let (_, sk_f5_hits) =
            render_send_keys_rgba(1920, 1080, &cfg, "f5", 0, None, None, 2.0);
        assert!(sk_f5_hits.iter().any(|h| matches!(
            &h.action,
            CardAction::SendRemoteKeys { label, keysyms }
                if label == "Ctrl+Alt+Shift+F5" && keysyms == &[0xffe3, 0xffe9, 0xffe1, 0xffc2]
        )));

        let banner = render_top_banner_rgba(
            1920,
            1080,
            "HOTKEYS (MOONLIGHT)",
            &cfg.compact_cheatsheet_lines(),
            Accent::Blue,
            2.0,
        );
        // Bottom-left pixel must stay completely transparent so live video shines through.
        let bottom_left = (1079 * 1920) * 4;
        assert_eq!(&banner[bottom_left..bottom_left + 4], &[0, 0, 0, 0]);
        assert!(banner.chunks_exact(4).any(|p| p == TEXT_PRIMARY));

        // Loading card embeds compact hotkey cheatsheet footer lines.
        let loading = StatusCard::connecting(Some("DP-0"), Some(&cfg));
        assert!(!loading.footer_lines.is_empty());
        let (load_rgba, _) =
            render_card_rgba_interactive(1280, 720, &loading, false, 1.0, None, None);
        assert!(load_rgba.chunks_exact(4).any(|p| p == TEXT_PRIMARY));
    }

    #[test]
    fn cheatsheet_send_keys_and_switcher_never_overflow_text_outside_card_bounds() {
        let assert_text_within_card = |label: &str, w: u32, h: u32, rgba: &[u8]| {
            let mut min_card_x = w;
            let mut max_card_x = 0u32;
            for y in 0..h {
                for x in 0..w {
                    let off = ((y * w + x) * 4) as usize;
                    let px = &rgba[off..off + 4];
                    if px == CARD_BORDER || px == CARD_BG {
                        min_card_x = min_card_x.min(x);
                        max_card_x = max_card_x.max(x);
                    }
                }
            }
            assert!(
                min_card_x < max_card_x,
                "{label} ({w}x{h}): card border not found"
            );
            for y in 0..h {
                for x in 0..w {
                    let off = ((y * w + x) * 4) as usize;
                    let px = &rgba[off..off + 4];
                    if px == TEXT_PRIMARY || px == TEXT_SECONDARY || px == TEXT_MUTED {
                        assert!(
                            x >= min_card_x && x <= max_card_x,
                            "{label} ({w}x{h}): text pixel at ({x},{y}) overflowed card [{min_card_x}..={max_card_x}]"
                        );
                    }
                }
            }
        };

        let cfg = HotkeyConfig::default();
        let monitors = vec![Source {
            id: 1,
            title: "DP-1".into(),
            app: String::new(),
            kind: "screen".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            parent: None,
            primary: true,
            refresh_hz: Some(60),
        }];
        let apps = vec!["Firefox".into()];

        for (w, h, dpi) in [(1280, 720, 1.0), (800, 600, 1.0), (480, 360, 1.0), (1920, 1080, 2.0)] {
            let (cs, _) = render_cheatsheet_rgba(w, h, &cfg, false, "", 0, None, None, dpi);
            assert_text_within_card("cheatsheet", w, h, &cs);

            let (sk, _) = render_send_keys_rgba(w, h, &cfg, "", 0, None, None, dpi);
            assert_text_within_card("send_keys", w, h, &sk);

            let (sw, _) = render_switcher_rgba(
                w,
                h,
                &monitors,
                &apps,
                &Selection::Layout,
                0,
                false,
                false,
                ClipboardDirection::RemoteToLocalOnly,
                true,
                false,
                true,
                false,
                true,
                None,
                None,
                dpi,
            );
            assert_text_within_card("switcher", w, h, &sw);
        }
    }
}
