//! Automatic hotplug gamepad forwarding over Linux `evdev` + `inotify` (viewer) and `/dev/uinput`
//! virtual Xbox 360 controllers with dual-motor `FF_RUMBLE` feedback (host).
//!
//! Zero virtual devices are created on the host until a physical controller is actually detected on
//! the viewer, and zero CPU is used while no gamepad is attached or idle (`poll` on `inotify` +
//! `evdev` + `eventfd`).

#[cfg(unix)]
use crate::protocol::ClientMessage;
use crate::protocol::Input;
#[cfg(unix)]
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
#[cfg(unix)]
use std::{
    collections::{HashSet, VecDeque},
    ffi::CStr,
    fs::{File, OpenOptions},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(windows)]
pub use crate::win32_gamepad::{HostGamepadManager, ViewerGamepadManager};
#[cfg(unix)]
pub use unix_gamepad::{HostGamepadManager, ViewerGamepadManager};

pub const MAX_GAMEPAD_SLOTS: usize = 4;

/// Standardized Xbox 360 button bitmask shared between viewer and host.
pub mod btn {
    pub const A: u16 = 1 << 0;
    pub const B: u16 = 1 << 1;
    pub const X: u16 = 1 << 2;
    pub const Y: u16 = 1 << 3;
    pub const LB: u16 = 1 << 4;
    pub const RB: u16 = 1 << 5;
    pub const BACK: u16 = 1 << 6;
    pub const START: u16 = 1 << 7;
    pub const GUIDE: u16 = 1 << 8;
    pub const LS: u16 = 1 << 9;
    pub const RS: u16 = 1 << 10;
    pub const DPAD_UP: u16 = 1 << 11;
    pub const DPAD_DOWN: u16 = 1 << 12;
    pub const DPAD_LEFT: u16 = 1 << 13;
    pub const DPAD_RIGHT: u16 = 1 << 14;
}

const UINPUT_PATH: &str = "/dev/uinput";
const DEV_INPUT_DIR: &str = "/dev/input";
const SELF_NAME_PREFIX: &str = "IrohView ";

// Linux <linux/input-event-codes.h>
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const EV_FF: u16 = 0x15;
const EV_UINPUT: u16 = 0x0101;
const SYN_REPORT: u16 = 0x00;

const BTN_SOUTH: u16 = 0x130;
const BTN_EAST: u16 = 0x131;
const BTN_NORTH: u16 = 0x133;
const BTN_WEST: u16 = 0x134;
const BTN_TL: u16 = 0x136;
const BTN_TR: u16 = 0x137;
const BTN_TL2: u16 = 0x138;
const BTN_TR2: u16 = 0x139;
const BTN_SELECT: u16 = 0x13a;
const BTN_START: u16 = 0x13b;
const BTN_MODE: u16 = 0x13c;
const BTN_THUMBL: u16 = 0x13d;
const BTN_THUMBR: u16 = 0x13e;
const BTN_DPAD_UP: u16 = 0x220;
const BTN_DPAD_DOWN: u16 = 0x221;
const BTN_DPAD_LEFT: u16 = 0x222;
const BTN_DPAD_RIGHT: u16 = 0x223;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02;
const ABS_RX: u16 = 0x03;
const ABS_RY: u16 = 0x04;
const ABS_RZ: u16 = 0x05;
const ABS_GAS: u16 = 0x09;
const ABS_BRAKE: u16 = 0x0a;
const ABS_HAT0X: u16 = 0x10;
const ABS_HAT0Y: u16 = 0x11;

const FF_RUMBLE: u16 = 0x50;
const UI_FF_UPLOAD: u16 = 1;
const UI_FF_ERASE: u16 = 2;

const BUS_USB: u16 = 0x03;
const XBOX360_VENDOR: u16 = 0x045e;
const XBOX360_PRODUCT: u16 = 0x028e;
const XBOX360_VERSION: u16 = 0x0110;
const UINPUT_MAX_NAME_SIZE: usize = 80;

#[cfg(unix)]
mod unix_ioctls {
    use super::*;

// Linux <asm-generic/ioctl.h> encoding (identical on x86_64 and aarch64)
pub const IOC_WRITE: u32 = 1;
pub const IOC_READ: u32 = 2;

pub const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> libc::Ioctl {
    ((dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)) as libc::Ioctl
}

pub const UI_DEV_CREATE: libc::Ioctl = ioc(0, b'U', 1, 0);
pub const UI_DEV_DESTROY: libc::Ioctl = ioc(0, b'U', 2, 0);
pub const UI_DEV_SETUP: libc::Ioctl = ioc(IOC_WRITE, b'U', 3, std::mem::size_of::<UinputSetup>());
pub const UI_ABS_SETUP: libc::Ioctl = ioc(IOC_WRITE, b'U', 4, std::mem::size_of::<UinputAbsSetup>());
pub const UI_SET_EVBIT: libc::Ioctl = ioc(IOC_WRITE, b'U', 100, std::mem::size_of::<libc::c_int>());
pub const UI_SET_KEYBIT: libc::Ioctl = ioc(IOC_WRITE, b'U', 101, std::mem::size_of::<libc::c_int>());
pub const UI_SET_ABSBIT: libc::Ioctl = ioc(IOC_WRITE, b'U', 103, std::mem::size_of::<libc::c_int>());
pub const UI_SET_FFBIT: libc::Ioctl = ioc(IOC_WRITE, b'U', 107, std::mem::size_of::<libc::c_int>());
pub const UI_BEGIN_FF_UPLOAD: libc::Ioctl = ioc(
    IOC_READ | IOC_WRITE,
    b'U',
    200,
    std::mem::size_of::<UinputFfUpload>(),
);
pub const UI_END_FF_UPLOAD: libc::Ioctl = ioc(
    IOC_WRITE,
    b'U',
    201,
    std::mem::size_of::<UinputFfUpload>(),
);
pub const UI_BEGIN_FF_ERASE: libc::Ioctl = ioc(
    IOC_READ | IOC_WRITE,
    b'U',
    202,
    std::mem::size_of::<UinputFfErase>(),
);
pub const UI_END_FF_ERASE: libc::Ioctl = ioc(
    IOC_WRITE,
    b'U',
    203,
    std::mem::size_of::<UinputFfErase>(),
);

pub const EVIOCSFF: libc::Ioctl = ioc(IOC_WRITE, b'E', 0x80, std::mem::size_of::<FfEffect>());
pub const EVIOCRMFF: libc::Ioctl = ioc(IOC_WRITE, b'E', 0x81, std::mem::size_of::<libc::c_int>());

pub const fn eviocgname(len: usize) -> libc::Ioctl {
    ioc(IOC_READ, b'E', 0x06, len)
}

pub const fn eviocgkey(len: usize) -> libc::Ioctl {
    ioc(IOC_READ, b'E', 0x18, len)
}

pub const fn eviocgbit(ev: u8, len: usize) -> libc::Ioctl {
    ioc(IOC_READ, b'E', 0x20 + ev, len)
}

pub const fn eviocgabs(abs: u8) -> libc::Ioctl {
    ioc(IOC_READ, b'E', 0x40 + abs, std::mem::size_of::<libc::input_absinfo>())
}

#[repr(C)]
pub struct UinputSetup {
    pub id: libc::input_id,
    pub name: [libc::c_char; UINPUT_MAX_NAME_SIZE],
    pub ff_effects_max: u32,
}

#[repr(C)]
pub struct UinputAbsSetup {
    pub code: u16,
    pub _pad: u16,
    pub absinfo: libc::input_absinfo,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FfTrigger {
    pub button: u16,
    pub interval: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FfReplay {
    pub length: u16,
    pub delay: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FfRumbleEffect {
    pub strong_magnitude: u16,
    pub weak_magnitude: u16,
}

/// Binary-compatible with Linux `struct ff_effect` (48 bytes on 64-bit, 44 bytes on 32-bit).
#[repr(C)]
#[derive(Clone, Copy)]
pub union FfEffectUnion {
    pub rumble: FfRumbleEffect,
    /// `ff_periodic_effect` contains a pointer (`custom_data: *mut i16`), fixing both alignment
    /// and union size (32 bytes on 64-bit, 28 bytes on 32-bit) across architectures.
    pub _pad: [usize; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FfEffect {
    pub effect_type: u16,
    pub id: i16,
    pub direction: u16,
    pub trigger: FfTrigger,
    pub replay: FfReplay,
    pub u: FfEffectUnion,
}

impl FfEffect {
    pub fn zeroed() -> Self {
        unsafe { std::mem::zeroed() }
    }

    pub fn rumble(id: i16, strong: u16, weak: u16, length_ms: u16) -> Self {
        let mut e = Self::zeroed();
        e.effect_type = FF_RUMBLE;
        e.id = id;
        e.replay = FfReplay {
            length: length_ms,
            delay: 0,
        };
        e.u = FfEffectUnion {
            rumble: FfRumbleEffect {
                strong_magnitude: strong,
                weak_magnitude: weak,
            },
        };
        e
    }
}

#[repr(C)]
pub struct UinputFfUpload {
    pub request_id: u32,
    pub retval: i32,
    pub effect: FfEffect,
    pub old: FfEffect,
}

#[repr(C)]
pub struct UinputFfErase {
    pub request_id: u32,
    pub retval: i32,
    pub effect_id: u32,
}
}
#[cfg(unix)]
use unix_ioctls::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GamepadSnapshot {
    pub buttons: u16,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
    pub lt: u8,
    pub rt: u8,
}

impl GamepadSnapshot {
    pub fn to_input(self, slot: u8) -> Input {
        Input::GamepadState {
            slot,
            buttons: self.buttons,
            lx: self.lx,
            ly: self.ly,
            rx: self.rx,
            ry: self.ry,
            lt: self.lt,
            rt: self.rt,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxisRange {
    pub min: i32,
    pub max: i32,
    pub flat: i32,
}

impl AxisRange {
    pub const SIGNED_16: Self = Self {
        min: -32768,
        max: 32767,
        flat: 0,
    };
    #[cfg(test)]
    pub const UNSIGNED_8: Self = Self {
        min: 0,
        max: 255,
        flat: 0,
    };
}

/// Linearly normalize an arbitrary evdev stick axis range (e.g. `-32768..32767` Xbox, `0..255`
/// DualShock/DualSense, `-32767..32767` Switch Pro) into Xbox 360 `-32768..=32767`.
pub fn normalize_signed_axis(val: i32, range: AxisRange) -> i16 {
    if range.max <= range.min {
        return 0;
    }
    let min = i64::from(range.min);
    let max = i64::from(range.max);
    let clamped = i64::from(val).clamp(min, max);
    let mid = (min + max) / 2;
    if range.flat > 0 && (clamped - mid).abs() <= i64::from(range.flat) {
        return 0;
    }
    if range.min == -32768 && range.max == 32767 {
        return clamped as i16;
    }
    let span = max - min;
    let scaled = ((clamped - min) * 65_535 + span / 2) / span - 32_768;
    scaled.clamp(-32_768, 32_767) as i16
}

/// Linearly normalize an arbitrary trigger axis range (`0..255`, `0..1023`, `-32768..32767`)
/// into Xbox 360 `0..=255`.
pub fn normalize_trigger_axis(val: i32, range: AxisRange) -> u8 {
    if range.max <= range.min {
        return 0;
    }
    let min = i64::from(range.min);
    let max = i64::from(range.max);
    let clamped = i64::from(val).clamp(min, max);
    let span = max - min;
    let scaled = ((clamped - min) * 255 + span / 2) / span;
    scaled.clamp(0, 255) as u8
}

/// Pure evdev event reducer mapping standard Linux Gamepad Spec events to `GamepadSnapshot`.
#[derive(Debug, Clone)]
pub struct GamepadNormalizer {
    pub lx_range: AxisRange,
    pub ly_range: AxisRange,
    pub rx_range: AxisRange,
    pub ry_range: AxisRange,
    pub lt_range: Option<AxisRange>,
    pub rt_range: Option<AxisRange>,
    current: GamepadSnapshot,
    last_emitted: Option<GamepadSnapshot>,
    hat_x: i32,
    hat_y: i32,
    dpad_key_mask: u16,
}

impl GamepadNormalizer {
    pub fn new(
        lx_range: AxisRange,
        ly_range: AxisRange,
        rx_range: AxisRange,
        ry_range: AxisRange,
        lt_range: Option<AxisRange>,
        rt_range: Option<AxisRange>,
    ) -> Self {
        Self {
            lx_range,
            ly_range,
            rx_range,
            ry_range,
            lt_range,
            rt_range,
            current: GamepadSnapshot::default(),
            last_emitted: None,
            hat_x: 0,
            hat_y: 0,
            dpad_key_mask: 0,
        }
    }

    fn update_dpad(&mut self) {
        let mut mask = self.dpad_key_mask;
        if self.hat_y < 0 {
            mask |= btn::DPAD_UP;
        } else if self.hat_y > 0 {
            mask |= btn::DPAD_DOWN;
        }
        if self.hat_x < 0 {
            mask |= btn::DPAD_LEFT;
        } else if self.hat_x > 0 {
            mask |= btn::DPAD_RIGHT;
        }
        let dpad_all = btn::DPAD_UP | btn::DPAD_DOWN | btn::DPAD_LEFT | btn::DPAD_RIGHT;
        self.current.buttons = (self.current.buttons & !dpad_all) | mask;
    }

    pub fn apply_event(&mut self, ev_type: u16, code: u16, value: i32) {
        match ev_type {
            EV_KEY => {
                let pressed = value != 0;
                match code {
                    BTN_SOUTH => Self::set_bit(&mut self.current.buttons, btn::A, pressed),
                    BTN_EAST => Self::set_bit(&mut self.current.buttons, btn::B, pressed),
                    BTN_WEST => Self::set_bit(&mut self.current.buttons, btn::X, pressed),
                    BTN_NORTH => Self::set_bit(&mut self.current.buttons, btn::Y, pressed),
                    BTN_TL => Self::set_bit(&mut self.current.buttons, btn::LB, pressed),
                    BTN_TR => Self::set_bit(&mut self.current.buttons, btn::RB, pressed),
                    BTN_SELECT => Self::set_bit(&mut self.current.buttons, btn::BACK, pressed),
                    BTN_START => Self::set_bit(&mut self.current.buttons, btn::START, pressed),
                    BTN_MODE => Self::set_bit(&mut self.current.buttons, btn::GUIDE, pressed),
                    BTN_THUMBL => Self::set_bit(&mut self.current.buttons, btn::LS, pressed),
                    BTN_THUMBR => Self::set_bit(&mut self.current.buttons, btn::RS, pressed),
                    BTN_DPAD_UP => {
                        Self::set_bit(&mut self.dpad_key_mask, btn::DPAD_UP, pressed);
                        self.update_dpad();
                    }
                    BTN_DPAD_DOWN => {
                        Self::set_bit(&mut self.dpad_key_mask, btn::DPAD_DOWN, pressed);
                        self.update_dpad();
                    }
                    BTN_DPAD_LEFT => {
                        Self::set_bit(&mut self.dpad_key_mask, btn::DPAD_LEFT, pressed);
                        self.update_dpad();
                    }
                    BTN_DPAD_RIGHT => {
                        Self::set_bit(&mut self.dpad_key_mask, btn::DPAD_RIGHT, pressed);
                        self.update_dpad();
                    }
                    // Digital trigger fallback for controllers without analog ABS_Z/ABS_RZ
                    // (e.g. Nintendo Switch Pro).
                    BTN_TL2 if self.lt_range.is_none() => {
                        self.current.lt = if pressed { 255 } else { 0 };
                    }
                    BTN_TR2 if self.rt_range.is_none() => {
                        self.current.rt = if pressed { 255 } else { 0 };
                    }
                    _ => {}
                }
            }
            EV_ABS => match code {
                ABS_X => self.current.lx = normalize_signed_axis(value, self.lx_range),
                ABS_Y => self.current.ly = normalize_signed_axis(value, self.ly_range),
                ABS_RX => self.current.rx = normalize_signed_axis(value, self.rx_range),
                ABS_RY => self.current.ry = normalize_signed_axis(value, self.ry_range),
                ABS_Z | ABS_BRAKE => {
                    if let Some(r) = self.lt_range {
                        self.current.lt = normalize_trigger_axis(value, r);
                    }
                }
                ABS_RZ | ABS_GAS => {
                    if let Some(r) = self.rt_range {
                        self.current.rt = normalize_trigger_axis(value, r);
                    }
                }
                ABS_HAT0X => {
                    self.hat_x = value;
                    self.update_dpad();
                }
                ABS_HAT0Y => {
                    self.hat_y = value;
                    self.update_dpad();
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn set_bit(mask: &mut u16, bit: u16, on: bool) {
        if on {
            *mask |= bit;
        } else {
            *mask &= !bit;
        }
    }

    /// Return the current snapshot if it differs from the last emitted snapshot.
    pub fn take_changed(&mut self) -> Option<GamepadSnapshot> {
        if self.last_emitted == Some(self.current) {
            None
        } else {
            self.last_emitted = Some(self.current);
            Some(self.current)
        }
    }

    /// Return a neutral (all-released) snapshot if the host currently holds non-neutral state.
    pub fn take_neutral_if_active(&mut self) -> Option<GamepadSnapshot> {
        let neutral = GamepadSnapshot::default();
        if self.last_emitted.is_some_and(|s| s != neutral) {
            self.last_emitted = Some(neutral);
            Some(neutral)
        } else {
            None
        }
    }
}

/// Pure host-side rumble effect tracker per virtual gamepad slot.
#[derive(Debug, Default)]
pub struct RumbleTable {
    effects: HashMap<i16, (u16, u16)>,
    active_id: Option<i16>,
    last_sent: (u16, u16),
}

impl RumbleTable {
    pub fn upload(&mut self, id: i16, strong: u16, weak: u16) -> Option<(u16, u16)> {
        self.effects.insert(id, (strong, weak));
        if self.active_id == Some(id) {
            self.emit_if_changed((strong, weak))
        } else {
            None
        }
    }

    pub fn erase(&mut self, id: i16) -> Option<(u16, u16)> {
        self.effects.remove(&id);
        if self.active_id == Some(id) {
            self.active_id = None;
            self.emit_if_changed((0, 0))
        } else {
            None
        }
    }

    pub fn play(&mut self, id: i16, repeat: i32) -> Option<(u16, u16)> {
        if repeat > 0 {
            let mags = self.effects.get(&id).copied().unwrap_or((0, 0));
            self.active_id = Some(id);
            self.emit_if_changed(mags)
        } else if self.active_id == Some(id) {
            self.active_id = None;
            self.emit_if_changed((0, 0))
        } else {
            None
        }
    }

    pub fn stop(&mut self) -> Option<(u16, u16)> {
        self.active_id = None;
        self.emit_if_changed((0, 0))
    }

    fn emit_if_changed(&mut self, next: (u16, u16)) -> Option<(u16, u16)> {
        if next != self.last_sent {
            self.last_sent = next;
            Some(next)
        } else {
            None
        }
    }
}

#[cfg(unix)]
mod unix_gamepad {
    use super::*;

// ============================================================================
// Host side: lazy `/dev/uinput` virtual Xbox 360 gamepad + FF_RUMBLE reader
// ============================================================================

pub(super) fn ev(type_: u16, code: u16, value: i32) -> libc::input_event {
    libc::input_event {
        time: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        type_,
        code,
        value,
    }
}

pub(super) fn write_events(file: &File, events: &[libc::input_event]) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let bytes = unsafe {
        std::slice::from_raw_parts(
            events.as_ptr().cast::<u8>(),
            std::mem::size_of_val(events),
        )
    };
    let mut written = 0;
    while written < bytes.len() {
        let n = unsafe {
            libc::write(
                file.as_raw_fd(),
                bytes[written..].as_ptr().cast(),
                bytes.len() - written,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("writing uinput gamepad events");
        }
        written += n as usize;
    }
    Ok(())
}

pub(super) fn ioctl_ok(fd: RawFd, req: libc::Ioctl, arg: libc::c_ulong) -> Result<()> {
    let ret = unsafe { libc::ioctl(fd, req, arg) };
    ensure!(
        ret >= 0,
        "uinput ioctl 0x{req:x} failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

pub(super) fn setup_abs(fd: RawFd, code: u16, min: i32, max: i32, fuzz: i32, flat: i32) -> Result<()> {
    ioctl_ok(fd, UI_SET_ABSBIT, code as libc::c_ulong)?;
    let setup = UinputAbsSetup {
        code,
        _pad: 0,
        absinfo: libc::input_absinfo {
            value: 0,
            minimum: min,
            maximum: max,
            fuzz,
            flat,
            resolution: 0,
        },
    };
    let ret = unsafe { libc::ioctl(fd, UI_ABS_SETUP, &setup) };
    ensure!(
        ret >= 0,
        "uinput UI_ABS_SETUP(0x{code:x}) failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn make_gamepad_setup(display_name: &str) -> UinputSetup {
    let mut name_buf = [0 as libc::c_char; UINPUT_MAX_NAME_SIZE];
    let clean: String = display_name
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(40)
        .collect();
    let full = if clean.is_empty() {
        "IrohView Xbox 360 Pad".to_owned()
    } else if clean.starts_with(SELF_NAME_PREFIX) {
        clean
    } else {
        format!("{SELF_NAME_PREFIX}Gamepad ({clean})")
    };
    let bytes = full.as_bytes();
    let len = bytes.len().min(UINPUT_MAX_NAME_SIZE - 1);
    for (dst, &b) in name_buf.iter_mut().zip(&bytes[..len]) {
        *dst = b as libc::c_char;
    }
    UinputSetup {
        id: libc::input_id {
            bustype: BUS_USB,
            vendor: XBOX360_VENDOR,
            product: XBOX360_PRODUCT,
            version: XBOX360_VERSION,
        },
        name: name_buf,
        ff_effects_max: 16,
    }
}

/// RAII kernel virtual Xbox 360 gamepad via `/dev/uinput` (`UI_DEV_DESTROY` on drop).
pub struct VirtualGamepad {
    file: File,
    last_state: GamepadSnapshot,
    rumble: RumbleTable,
}

impl VirtualGamepad {
    pub fn create(remote_name: &str) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(UINPUT_PATH)
            .with_context(|| format!("cannot open {UINPUT_PATH} for virtual gamepad"))?;
        let fd = file.as_raw_fd();

        ioctl_ok(fd, UI_SET_EVBIT, EV_KEY as libc::c_ulong)?;
        ioctl_ok(fd, UI_SET_EVBIT, EV_ABS as libc::c_ulong)?;
        ioctl_ok(fd, UI_SET_EVBIT, EV_FF as libc::c_ulong)?;
        ioctl_ok(fd, UI_SET_FFBIT, FF_RUMBLE as libc::c_ulong)?;

        for key in [
            BTN_SOUTH,
            BTN_EAST,
            BTN_WEST,
            BTN_NORTH,
            BTN_TL,
            BTN_TR,
            BTN_SELECT,
            BTN_START,
            BTN_MODE,
            BTN_THUMBL,
            BTN_THUMBR,
        ] {
            ioctl_ok(fd, UI_SET_KEYBIT, key as libc::c_ulong)?;
        }

        setup_abs(fd, ABS_X, -32768, 32767, 16, 128)?;
        setup_abs(fd, ABS_Y, -32768, 32767, 16, 128)?;
        setup_abs(fd, ABS_RX, -32768, 32767, 16, 128)?;
        setup_abs(fd, ABS_RY, -32768, 32767, 16, 128)?;
        setup_abs(fd, ABS_Z, 0, 255, 0, 0)?;
        setup_abs(fd, ABS_RZ, 0, 255, 0, 0)?;
        setup_abs(fd, ABS_HAT0X, -1, 1, 0, 0)?;
        setup_abs(fd, ABS_HAT0Y, -1, 1, 0, 0)?;

        let setup = make_gamepad_setup(remote_name);
        let ret = unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup) };
        ensure!(
            ret >= 0,
            "uinput UI_DEV_SETUP failed: {}",
            std::io::Error::last_os_error()
        );
        ioctl_ok(fd, UI_DEV_CREATE, 0)?;
        Ok(Self {
            file,
            last_state: GamepadSnapshot::default(),
            rumble: RumbleTable::default(),
        })
    }

    pub fn apply(&mut self, next: GamepadSnapshot) -> Result<()> {
        if next == self.last_state {
            return Ok(());
        }
        let prev = self.last_state;
        let mut events = Vec::with_capacity(22);

        const KEY_MAP: &[(u16, u16)] = &[
            (btn::A, BTN_SOUTH),
            (btn::B, BTN_EAST),
            (btn::X, BTN_WEST),
            (btn::Y, BTN_NORTH),
            (btn::LB, BTN_TL),
            (btn::RB, BTN_TR),
            (btn::BACK, BTN_SELECT),
            (btn::START, BTN_START),
            (btn::GUIDE, BTN_MODE),
            (btn::LS, BTN_THUMBL),
            (btn::RS, BTN_THUMBR),
        ];
        let changed_btns = prev.buttons ^ next.buttons;
        for &(bit, code) in KEY_MAP {
            if changed_btns & bit != 0 {
                events.push(ev(EV_KEY, code, i32::from(next.buttons & bit != 0)));
            }
        }

        let hat_x = |b: u16| -> i32 {
            if b & btn::DPAD_LEFT != 0 {
                -1
            } else if b & btn::DPAD_RIGHT != 0 {
                1
            } else {
                0
            }
        };
        let hat_y = |b: u16| -> i32 {
            if b & btn::DPAD_UP != 0 {
                -1
            } else if b & btn::DPAD_DOWN != 0 {
                1
            } else {
                0
            }
        };
        if hat_x(prev.buttons) != hat_x(next.buttons) {
            events.push(ev(EV_ABS, ABS_HAT0X, hat_x(next.buttons)));
        }
        if hat_y(prev.buttons) != hat_y(next.buttons) {
            events.push(ev(EV_ABS, ABS_HAT0Y, hat_y(next.buttons)));
        }
        if prev.lx != next.lx {
            events.push(ev(EV_ABS, ABS_X, i32::from(next.lx)));
        }
        if prev.ly != next.ly {
            events.push(ev(EV_ABS, ABS_Y, i32::from(next.ly)));
        }
        if prev.rx != next.rx {
            events.push(ev(EV_ABS, ABS_RX, i32::from(next.rx)));
        }
        if prev.ry != next.ry {
            events.push(ev(EV_ABS, ABS_RY, i32::from(next.ry)));
        }
        if prev.lt != next.lt {
            events.push(ev(EV_ABS, ABS_Z, i32::from(next.lt)));
        }
        if prev.rt != next.rt {
            events.push(ev(EV_ABS, ABS_RZ, i32::from(next.rt)));
        }

        if !events.is_empty() {
            events.push(ev(EV_SYN, SYN_REPORT, 0));
            write_events(&self.file, &events)?;
        }
        self.last_state = next;
        Ok(())
    }

    /// Drain pending kernel force-feedback upload/erase/play events on this virtual gamepad.
    pub fn poll_rumble(&mut self) -> Option<(u16, u16)> {
        let fd = self.file.as_raw_fd();
        let mut latest = None;
        let mut raw: libc::input_event = unsafe { std::mem::zeroed() };
        loop {
            let n = unsafe {
                libc::read(
                    fd,
                    (&mut raw as *mut libc::input_event).cast(),
                    std::mem::size_of::<libc::input_event>(),
                )
            };
            if n < std::mem::size_of::<libc::input_event>() as isize {
                break;
            }
            match raw.type_ {
                EV_UINPUT if raw.code == UI_FF_UPLOAD => {
                    let mut upload: UinputFfUpload = unsafe { std::mem::zeroed() };
                    upload.request_id = raw.value as u32;
                    if unsafe { libc::ioctl(fd, UI_BEGIN_FF_UPLOAD, &mut upload) } >= 0 {
                        if upload.effect.effect_type == FF_RUMBLE {
                            let r = unsafe { upload.effect.u.rumble };
                            if let Some(mags) = self.rumble.upload(
                                upload.effect.id,
                                r.strong_magnitude,
                                r.weak_magnitude,
                            ) {
                                latest = Some(mags);
                            }
                        }
                        upload.retval = 0;
                        let _ = unsafe { libc::ioctl(fd, UI_END_FF_UPLOAD, &upload) };
                    }
                }
                EV_UINPUT if raw.code == UI_FF_ERASE => {
                    let mut erase: UinputFfErase = unsafe { std::mem::zeroed() };
                    erase.request_id = raw.value as u32;
                    if unsafe { libc::ioctl(fd, UI_BEGIN_FF_ERASE, &mut erase) } >= 0 {
                        if let Some(mags) = self.rumble.erase(erase.effect_id as i16) {
                            latest = Some(mags);
                        }
                        erase.retval = 0;
                        let _ = unsafe { libc::ioctl(fd, UI_END_FF_ERASE, &erase) };
                    }
                }
                EV_FF => {
                    if let Some(mags) = self.rumble.play(raw.code as i16, raw.value) {
                        latest = Some(mags);
                    }
                }
                _ => {}
            }
        }
        latest
    }
}

impl Drop for VirtualGamepad {
    fn drop(&mut self) {
        let _ = self.apply(GamepadSnapshot::default());
        unsafe {
            libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY);
        }
    }
}

/// Manages lazily-created host virtual gamepads (0..MAX_GAMEPAD_SLOTS).
#[derive(Default)]
pub struct HostGamepadManager {
    slots: [Option<VirtualGamepad>; MAX_GAMEPAD_SLOTS],
    warned_uinput: bool,
}

impl HostGamepadManager {
    pub fn has_active(&self) -> bool {
        self.slots.iter().any(Option::is_some)
    }

    pub fn handle_input(&mut self, input: &Input) -> Option<(u8, u16, u16)> {
        match input {
            Input::GamepadConnect { slot, name } => {
                let idx = usize::from(*slot);
                if idx >= MAX_GAMEPAD_SLOTS {
                    return None;
                }
                if self.slots[idx].is_some() {
                    return None;
                }
                match VirtualGamepad::create(name) {
                    Ok(pad) => {
                        eprintln!("Virtual gamepad connected: slot {slot} ({name})");
                        self.slots[idx] = Some(pad);
                    }
                    Err(e) => {
                        if !self.warned_uinput {
                            self.warned_uinput = true;
                            eprintln!(
                                "Virtual gamepad unavailable (need write access to /dev/uinput): {e:#}"
                            );
                        }
                    }
                }
                None
            }
            Input::GamepadState {
                slot,
                buttons,
                lx,
                ly,
                rx,
                ry,
                lt,
                rt,
            } => {
                let idx = usize::from(*slot);
                if let Some(Some(pad)) = self.slots.get_mut(idx) {
                    let _ = pad.apply(GamepadSnapshot {
                        buttons: *buttons,
                        lx: *lx,
                        ly: *ly,
                        rx: *rx,
                        ry: *ry,
                        lt: *lt,
                        rt: *rt,
                    });
                }
                None
            }
            Input::GamepadDisconnect { slot } => {
                let idx = usize::from(*slot);
                if let Some(slot_ref) = self.slots.get_mut(idx)
                    && let Some(mut pad) = slot_ref.take()
                {
                    let stop = pad.rumble.stop().map(|(s, w)| (*slot, s, w));
                    eprintln!("Virtual gamepad disconnected: slot {slot}");
                    return stop;
                }
                None
            }
            Input::ReleaseAll => {
                for pad in self.slots.iter_mut().flatten() {
                    let _ = pad.apply(GamepadSnapshot::default());
                }
                None
            }
            _ => None,
        }
    }

    pub fn poll_rumble(&mut self) -> Vec<(u8, u16, u16)> {
        let mut out = Vec::new();
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if let Some(pad) = slot
                && let Some((strong, weak)) = pad.poll_rumble()
            {
                out.push((idx as u8, strong, weak));
            }
        }
        out
    }
}

// ============================================================================
// Viewer side: automatic `/dev/input` hotplug watcher (`inotify` + `evdev`)
// ============================================================================

fn bit_is_set(bits: &[u8], bit: usize) -> bool {
    bits.get(bit / 8)
        .is_some_and(|byte| (*byte & (1u8 << (bit % 8))) != 0)
}

fn read_abs_range(fd: RawFd, abs: u16) -> Option<AxisRange> {
    let mut info: libc::input_absinfo = unsafe { std::mem::zeroed() };
    let ret = unsafe { libc::ioctl(fd, eviocgabs(abs as u8), &mut info) };
    if ret < 0 || info.maximum <= info.minimum {
        return None;
    }
    Some(AxisRange {
        min: info.minimum,
        max: info.maximum,
        flat: info.flat,
    })
}

fn read_abs_value(fd: RawFd, abs: u16) -> Option<i32> {
    let mut info: libc::input_absinfo = unsafe { std::mem::zeroed() };
    let ret = unsafe { libc::ioctl(fd, eviocgabs(abs as u8), &mut info) };
    (ret >= 0).then_some(info.value)
}

struct OpenGamepad {
    slot: u8,
    path: PathBuf,
    name: String,
    file: File,
    writable_ff: bool,
    ff_effect_id: Option<i16>,
    normalizer: GamepadNormalizer,
}

impl OpenGamepad {
    fn probe(path: PathBuf, slot: u8) -> Option<Self> {
        let (file, writable_ff) = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
        {
            Ok(f) => (f, true),
            Err(_) => {
                let f = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                    .open(&path)
                    .ok()?;
                (f, false)
            }
        };
        let fd = file.as_raw_fd();

        let mut ev_bits = [0u8; 8];
        if unsafe { libc::ioctl(fd, eviocgbit(0, ev_bits.len()), ev_bits.as_mut_ptr()) } < 0 {
            return None;
        }
        if !bit_is_set(&ev_bits, EV_KEY as usize) || !bit_is_set(&ev_bits, EV_ABS as usize) {
            return None;
        }

        let mut key_bits = [0u8; 96];
        if unsafe {
            libc::ioctl(
                fd,
                eviocgbit(EV_KEY as u8, key_bits.len()),
                key_bits.as_mut_ptr(),
            )
        } < 0
        {
            return None;
        }
        // Standard Linux Gamepad Spec requires BTN_SOUTH (0x130 == BTN_GAMEPAD).
        if !bit_is_set(&key_bits, BTN_SOUTH as usize) {
            return None;
        }

        let mut name_buf = [0u8; 128];
        let name = if unsafe {
            libc::ioctl(fd, eviocgname(name_buf.len()), name_buf.as_mut_ptr())
        } >= 0
        {
            CStr::from_bytes_until_nul(&name_buf)
                .ok()
                .and_then(|s| s.to_str().ok())
                .unwrap_or("Gamepad")
                .trim()
                .to_owned()
        } else {
            "Gamepad".to_owned()
        };
        // Never re-capture our own virtual host gamepad if someone runs locally with --gamepad.
        if name.starts_with(SELF_NAME_PREFIX) {
            return None;
        }

        let mut abs_bits = [0u8; 8];
        if unsafe {
            libc::ioctl(
                fd,
                eviocgbit(EV_ABS as u8, abs_bits.len()),
                abs_bits.as_mut_ptr(),
            )
        } < 0
        {
            return None;
        }
        if !bit_is_set(&abs_bits, ABS_X as usize) || !bit_is_set(&abs_bits, ABS_Y as usize) {
            return None;
        }

        let lx_range = read_abs_range(fd, ABS_X).unwrap_or(AxisRange::SIGNED_16);
        let ly_range = read_abs_range(fd, ABS_Y).unwrap_or(AxisRange::SIGNED_16);
        let rx_range = read_abs_range(fd, ABS_RX).unwrap_or(AxisRange::SIGNED_16);
        let ry_range = read_abs_range(fd, ABS_RY).unwrap_or(AxisRange::SIGNED_16);
        let lt_range = read_abs_range(fd, ABS_Z).or_else(|| read_abs_range(fd, ABS_BRAKE));
        let rt_range = read_abs_range(fd, ABS_RZ).or_else(|| read_abs_range(fd, ABS_GAS));

        let mut normalizer =
            GamepadNormalizer::new(lx_range, ly_range, rx_range, ry_range, lt_range, rt_range);

        // Seed initial state from kernel so held axes/hats start synced.
        for abs in [
            ABS_X, ABS_Y, ABS_RX, ABS_RY, ABS_Z, ABS_RZ, ABS_BRAKE, ABS_GAS, ABS_HAT0X, ABS_HAT0Y,
        ] {
            if bit_is_set(&abs_bits, abs as usize)
                && let Some(val) = read_abs_value(fd, abs)
            {
                normalizer.apply_event(EV_ABS, abs, val);
            }
        }
        let mut key_state = [0u8; 96];
        if unsafe { libc::ioctl(fd, eviocgkey(key_state.len()), key_state.as_mut_ptr()) } >= 0 {
            for key in [
                BTN_SOUTH,
                BTN_EAST,
                BTN_WEST,
                BTN_NORTH,
                BTN_TL,
                BTN_TR,
                BTN_TL2,
                BTN_TR2,
                BTN_SELECT,
                BTN_START,
                BTN_MODE,
                BTN_THUMBL,
                BTN_THUMBR,
                BTN_DPAD_UP,
                BTN_DPAD_DOWN,
                BTN_DPAD_LEFT,
                BTN_DPAD_RIGHT,
            ] {
                if bit_is_set(&key_state, key as usize) {
                    normalizer.apply_event(EV_KEY, key, 1);
                }
            }
        }

        let mut ff_bits = [0u8; 16];
        let has_rumble = writable_ff
            && bit_is_set(&ev_bits, EV_FF as usize)
            && unsafe {
                libc::ioctl(
                    fd,
                    eviocgbit(EV_FF as u8, ff_bits.len()),
                    ff_bits.as_mut_ptr(),
                )
            } >= 0
            && bit_is_set(&ff_bits, FF_RUMBLE as usize);

        Some(Self {
            slot,
            path,
            name,
            file,
            writable_ff: has_rumble,
            ff_effect_id: None,
            normalizer,
        })
    }

    fn set_rumble(&mut self, strong: u16, weak: u16) {
        if !self.writable_ff {
            return;
        }
        let fd = self.file.as_raw_fd();
        if strong == 0 && weak == 0 {
            if let Some(id) = self.ff_effect_id {
                let stop = ev(EV_FF, id as u16, 0);
                let _ = write_events(&self.file, &[stop]);
            }
            return;
        }
        let mut effect = FfEffect::rumble(self.ff_effect_id.unwrap_or(-1), strong, weak, 10_000);
        if unsafe { libc::ioctl(fd, EVIOCSFF, &mut effect) } >= 0 {
            self.ff_effect_id = Some(effect.id);
            let play = ev(EV_FF, effect.id as u16, 1);
            let _ = write_events(&self.file, &[play]);
        }
    }

    fn stop_and_cleanup_ff(&mut self) {
        if !self.writable_ff {
            return;
        }
        if let Some(id) = self.ff_effect_id.take() {
            let stop = ev(EV_FF, id as u16, 0);
            let _ = write_events(&self.file, &[stop]);
            unsafe {
                libc::ioctl(self.file.as_raw_fd(), EVIOCRMFF, id as libc::c_int);
            }
        }
    }
}

impl Drop for OpenGamepad {
    fn drop(&mut self) {
        self.stop_and_cleanup_ff();
    }
}

pub struct ViewerGamepadManager {
    stop: Arc<AtomicBool>,
    focused: Arc<AtomicBool>,
    rumble_queue: Arc<Mutex<VecDeque<(u8, u16, u16)>>>,
    wake_fd: OwnedFd,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ViewerGamepadManager {
    pub fn start(
        commands: tokio::sync::mpsc::Sender<ClientMessage>,
        initial_focused: bool,
    ) -> Result<Self> {
        let raw_wake = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        ensure!(
            raw_wake >= 0,
            "eventfd failed: {}",
            std::io::Error::last_os_error()
        );
        let wake_fd = unsafe { OwnedFd::from_raw_fd(raw_wake) };
        let wake_raw = wake_fd.as_raw_fd();

        let stop = Arc::new(AtomicBool::new(false));
        let focused = Arc::new(AtomicBool::new(initial_focused));
        let rumble_queue = Arc::new(Mutex::new(VecDeque::new()));

        let stop_w = stop.clone();
        let focused_w = focused.clone();
        let rumble_w = rumble_queue.clone();
        let thread = std::thread::Builder::new()
            .name("gamepad-watch".into())
            .spawn(move || {
                watch_loop(wake_raw, stop_w, focused_w, rumble_w, commands);
            })?;

        Ok(Self {
            stop,
            focused,
            rumble_queue,
            wake_fd,
            thread: Some(thread),
        })
    }

    pub fn set_focused(&self, is_focused: bool) {
        let prev = self.focused.swap(is_focused, Ordering::AcqRel);
        if prev != is_focused {
            self.poke();
        }
    }

    pub fn rumble(&self, slot: u8, strong: u16, weak: u16) {
        if !self.focused.load(Ordering::Acquire) && (strong > 0 || weak > 0) {
            return;
        }
        {
            let mut q = self.rumble_queue.lock().unwrap();
            if q.len() >= 32 {
                q.pop_front();
            }
            q.push_back((slot, strong, weak));
        }
        self.poke();
    }

    fn poke(&self) {
        let one: u64 = 1;
        unsafe {
            libc::write(
                self.wake_fd.as_raw_fd(),
                (&one as *const u64).cast(),
                std::mem::size_of::<u64>(),
            );
        }
    }
}

impl Drop for ViewerGamepadManager {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.poke();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn drain_eventfd(fd: RawFd) {
    let mut val: u64 = 0;
    loop {
        let n = unsafe {
            libc::read(
                fd,
                (&mut val as *mut u64).cast(),
                std::mem::size_of::<u64>(),
            )
        };
        if n <= 0 {
            break;
        }
    }
}

fn scan_and_attach_gamepads(
    pads: &mut Vec<OpenGamepad>,
    focused: bool,
    commands: &tokio::sync::mpsc::Sender<ClientMessage>,
) {
    let Ok(entries) = std::fs::read_dir(DEV_INPUT_DIR) else {
        return;
    };
    let mut candidates: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("event"))
        })
        .collect();
    candidates.sort();

    let open_paths: HashSet<PathBuf> = pads.iter().map(|p| p.path.clone()).collect();
    let mut used_slots = [false; MAX_GAMEPAD_SLOTS];
    for p in pads.iter() {
        used_slots[usize::from(p.slot)] = true;
    }

    for path in candidates {
        if open_paths.contains(&path) {
            continue;
        }
        let Some(slot_idx) = used_slots.iter().position(|&used| !used) else {
            break;
        };
        if let Some(mut pad) = OpenGamepad::probe(path, slot_idx as u8) {
            used_slots[slot_idx] = true;
            eprintln!(
                "Gamepad detected: slot {} ({}) — forwarding to remote host",
                pad.slot, pad.name
            );
            let _ = commands.try_send(ClientMessage::Input(Input::GamepadConnect {
                slot: pad.slot,
                name: pad.name.clone(),
            }));
            if focused && let Some(snap) = pad.normalizer.take_changed() {
                let _ = commands.try_send(ClientMessage::Input(snap.to_input(pad.slot)));
            }
            pads.push(pad);
        }
    }
}

fn watch_loop(
    wake_fd: RawFd,
    stop: Arc<AtomicBool>,
    focused: Arc<AtomicBool>,
    rumble_queue: Arc<Mutex<VecDeque<(u8, u16, u16)>>>,
    commands: tokio::sync::mpsc::Sender<ClientMessage>,
) {
    let inotify_raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    let inotify_fd = (inotify_raw >= 0).then(|| unsafe { OwnedFd::from_raw_fd(inotify_raw) });
    if let Some(ref ifd) = inotify_fd {
        let dir = std::ffi::CString::new(DEV_INPUT_DIR).unwrap();
        // Watch IN_ATTRIB as well as IN_CREATE: udev creates /dev/input/eventN as root 0600 and
        // grants user ACLs moments later, firing IN_ATTRIB once the device becomes readable.
        let mask =
            libc::IN_CREATE | libc::IN_ATTRIB | libc::IN_DELETE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM;
        unsafe {
            libc::inotify_add_watch(ifd.as_raw_fd(), dir.as_ptr(), mask);
        }
    }

    let mut pads: Vec<OpenGamepad> = Vec::new();
    let mut was_focused = focused.load(Ordering::Acquire);
    scan_and_attach_gamepads(&mut pads, was_focused, &commands);

    let mut pollfds: Vec<libc::pollfd> = Vec::new();
    let mut inotify_buf = [0u8; 4096];
    let mut ev_buf = [ev(0, 0, 0); 64];

    while !stop.load(Ordering::Acquire) {
        pollfds.clear();
        pollfds.push(libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        });
        let inotify_idx = if let Some(ref ifd) = inotify_fd {
            let idx = pollfds.len();
            pollfds.push(libc::pollfd {
                fd: ifd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };
        let pads_start = pollfds.len();
        for pad in &pads {
            pollfds.push(libc::pollfd {
                fd: pad.file.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }

        let timeout_ms = if inotify_fd.is_some() { -1 } else { 1000 };
        let ret = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, timeout_ms) };
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if stop.load(Ordering::Acquire) {
            break;
        }

        if pollfds[0].revents & libc::POLLIN != 0 {
            drain_eventfd(wake_fd);
        }

        let is_focused = focused.load(Ordering::Acquire);
        if is_focused != was_focused {
            was_focused = is_focused;
            for pad in &mut pads {
                if !is_focused {
                    pad.set_rumble(0, 0);
                    if let Some(neutral) = pad.normalizer.take_neutral_if_active() {
                        let _ = commands.try_send(ClientMessage::Input(neutral.to_input(pad.slot)));
                    }
                } else if let Some(snap) = pad.normalizer.take_changed() {
                    let _ = commands.try_send(ClientMessage::Input(snap.to_input(pad.slot)));
                }
            }
        }

        // Apply queued host -> viewer rumble updates.
        loop {
            let next = rumble_queue.lock().unwrap().pop_front();
            let Some((slot, strong, weak)) = next else {
                break;
            };
            if let Some(pad) = pads.iter_mut().find(|p| p.slot == slot) {
                if is_focused {
                    pad.set_rumble(strong, weak);
                } else {
                    pad.set_rumble(0, 0);
                }
            }
        }

        // Read events from each open gamepad and detect disconnects.
        let mut disconnected_slots: Vec<u8> = Vec::new();
        let mut idx = 0usize;
        while idx < pads.len() {
            let revents = pollfds
                .get(pads_start + idx)
                .map_or(0, |p| p.revents);
            let mut dead = (revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0;
            if !dead && (revents & libc::POLLIN != 0) {
                let fd = pads[idx].file.as_raw_fd();
                loop {
                    let n = unsafe {
                        libc::read(
                            fd,
                            ev_buf.as_mut_ptr().cast(),
                            std::mem::size_of_val(&ev_buf),
                        )
                    };
                    if n < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::WouldBlock {
                            break;
                        }
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        dead = true;
                        break;
                    }
                    if n == 0 {
                        dead = true;
                        break;
                    }
                    let count = (n as usize) / std::mem::size_of::<libc::input_event>();
                    for event in &ev_buf[..count] {
                        if event.type_ == EV_SYN && event.code == SYN_REPORT {
                            if is_focused
                                && let Some(snap) = pads[idx].normalizer.take_changed()
                            {
                                let _ = commands.try_send(ClientMessage::Input(
                                    snap.to_input(pads[idx].slot),
                                ));
                            }
                        } else {
                            pads[idx]
                                .normalizer
                                .apply_event(event.type_, event.code, event.value);
                        }
                    }
                }
            }
            if dead {
                let removed = pads.remove(idx);
                eprintln!("Gamepad unplugged: slot {} ({})", removed.slot, removed.name);
                disconnected_slots.push(removed.slot);
                // Keep pollfds aligned by dropping the matching entry too.
                if pads_start + idx < pollfds.len() {
                    pollfds.remove(pads_start + idx);
                }
            } else {
                idx += 1;
            }
        }
        for slot in disconnected_slots {
            let _ = commands.try_send(ClientMessage::Input(Input::GamepadDisconnect { slot }));
        }

        // Rescan `/dev/input` on inotify activity (or periodic fallback if inotify failed).
        let should_rescan = match inotify_idx {
            Some(i) if pollfds[i].revents & libc::POLLIN != 0 => {
                if let Some(ref ifd) = inotify_fd {
                    while unsafe {
                        libc::read(
                            ifd.as_raw_fd(),
                            inotify_buf.as_mut_ptr().cast(),
                            inotify_buf.len(),
                        )
                    } > 0
                    {}
                }
                true
            }
            None => true,
            _ => false,
        };
        if should_rescan {
            // Also evict any pad whose device node disappeared even before read() noticed.
            let mut gone = Vec::new();
            pads.retain(|p| {
                if p.path.exists() {
                    true
                } else {
                    eprintln!("Gamepad removed: slot {} ({})", p.slot, p.name);
                    gone.push(p.slot);
                    false
                }
            });
            for slot in gone {
                let _ = commands.try_send(ClientMessage::Input(Input::GamepadDisconnect { slot }));
            }
            scan_and_attach_gamepads(&mut pads, is_focused, &commands);
        }
    }

    for mut pad in pads {
        pad.stop_and_cleanup_ff();
        let _ = commands.try_send(ClientMessage::Input(Input::GamepadDisconnect {
            slot: pad.slot,
        }));
    }
}
} // mod unix_gamepad

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use super::unix_gamepad::{ev, ioctl_ok, setup_abs, write_events};

    #[test]
    fn axis_normalization_handles_xbox_dualshock_and_switch_ranges() {
        // Standard Xbox 360 signed 16-bit stick passthrough.
        assert_eq!(normalize_signed_axis(-32768, AxisRange::SIGNED_16), -32768);
        assert_eq!(normalize_signed_axis(0, AxisRange::SIGNED_16), 0);
        assert_eq!(normalize_signed_axis(32767, AxisRange::SIGNED_16), 32767);

        // DualShock 4 / DualSense unsigned 0..255 stick range.
        assert_eq!(normalize_signed_axis(0, AxisRange::UNSIGNED_8), -32768);
        assert_eq!(normalize_signed_axis(255, AxisRange::UNSIGNED_8), 32767);
        assert!(normalize_signed_axis(128, AxisRange::UNSIGNED_8).abs() <= 130);

        // Flat deadzone snaps near-center drift cleanly to 0.
        let dz = AxisRange {
            min: 0,
            max: 255,
            flat: 8,
        };
        assert_eq!(normalize_signed_axis(127, dz), 0);
        assert_eq!(normalize_signed_axis(133, dz), 0);
        assert!(normalize_signed_axis(200, dz) > 15_000);

        // Trigger ranges: Xbox (0..255), DualSense (0..255), Xbox One/S (0..1023), signed (-32768..32767).
        assert_eq!(normalize_trigger_axis(0, AxisRange::UNSIGNED_8), 0);
        assert_eq!(normalize_trigger_axis(255, AxisRange::UNSIGNED_8), 255);
        assert_eq!(
            normalize_trigger_axis(512, AxisRange { min: 0, max: 1023, flat: 0 }),
            128
        );
        assert_eq!(normalize_trigger_axis(-32768, AxisRange::SIGNED_16), 0);
        assert_eq!(normalize_trigger_axis(32767, AxisRange::SIGNED_16), 255);
    }

    #[test]
    fn normalizer_maps_buttons_hats_digital_triggers_dedups_and_neutralizes_on_blur() {
        // Switch Pro-style controller: no analog triggers -> BTN_TL2/BTN_TR2 map to 0/255.
        let mut norm = GamepadNormalizer::new(
            AxisRange::SIGNED_16,
            AxisRange::SIGNED_16,
            AxisRange::SIGNED_16,
            AxisRange::SIGNED_16,
            None,
            None,
        );
        norm.apply_event(EV_KEY, BTN_SOUTH, 1);
        norm.apply_event(EV_KEY, BTN_TL2, 1);
        norm.apply_event(EV_ABS, ABS_HAT0X, -1);
        norm.apply_event(EV_ABS, ABS_X, 16_000);
        let snap = norm.take_changed().expect("initial non-zero state");
        assert_eq!(snap.buttons, btn::A | btn::DPAD_LEFT);
        assert_eq!(snap.lt, 255);
        assert_eq!(snap.lx, 16_000);
        // Duplicate frame with no change emits nothing.
        assert_eq!(norm.take_changed(), None);

        // Losing window focus neutralizes active controller state once.
        let neutral = norm
            .take_neutral_if_active()
            .expect("should neutralize held inputs");
        assert_eq!(neutral, GamepadSnapshot::default());
        assert_eq!(norm.take_neutral_if_active(), None);

        // Refocusing resyncs the still-held physical state.
        let resynced = norm.take_changed().expect("should resync physical state");
        assert_eq!(resynced, snap);
    }

    #[test]
    fn rumble_table_tracks_upload_play_overwrite_erase_and_dedups() {
        let mut table = RumbleTable::default();
        assert_eq!(table.upload(1, 40_000, 12_000), None);
        assert_eq!(table.play(1, 1), Some((40_000, 12_000)));
        // Repeated play with same magnitude is deduped.
        assert_eq!(table.play(1, 1), None);
        // In-place magnitude update while playing emits immediately.
        assert_eq!(table.upload(1, 60_000, 0), Some((60_000, 0)));
        // Erasing active effect stops rumble.
        assert_eq!(table.erase(1), Some((0, 0)));
        assert_eq!(table.stop(), None);
    }

    #[cfg(unix)]
    #[test]
    fn host_uinput_virtual_gamepad_lifecycle_when_available() {
        let mut mgr = HostGamepadManager::default();
        assert!(!mgr.has_active());
        if OpenOptions::new().read(true).write(true).open(UINPUT_PATH).is_err() {
            return;
        }
        mgr.handle_input(&Input::GamepadConnect {
            slot: 0,
            name: "Test Pad".into(),
        });
        assert!(mgr.has_active());
        mgr.handle_input(&Input::GamepadState {
            slot: 0,
            buttons: btn::A | btn::DPAD_UP,
            lx: 12_000,
            ly: -8_000,
            rx: 0,
            ry: 0,
            lt: 200,
            rt: 50,
        });
        mgr.handle_input(&Input::ReleaseAll);
        assert!(mgr.has_active(), "ReleaseAll neutralizes without unplugging");
        mgr.handle_input(&Input::GamepadDisconnect { slot: 0 });
        assert!(!mgr.has_active());
    }

    /// Real kernel-to-kernel end-to-end test: creates a simulated physical Xbox 360 gamepad via
    /// `/dev/uinput`, verifies `ViewerGamepadManager` hotplugs it via `inotify` + `evdev`,
    /// forwards real button/stick/trigger input to `HostGamepadManager`, delivers `FF_RUMBLE`
    /// feedback back to the simulated physical device, and detects kernel unplug cleanly.
    #[cfg(unix)]
    #[test]
    fn e2e_kernel_uinput_hotplug_input_and_rumble_round_trip() {
        let Ok(sim_file) = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(UINPUT_PATH)
        else {
            eprintln!("/dev/uinput not writable; skipping live gamepad e2e test");
            return;
        };
        let sim_fd = sim_file.as_raw_fd();
        let sim_name = format!("SimE2EPad-{}", std::process::id());

        // Create simulated physical controller (does NOT start with "IrohView ").
        ioctl_ok(sim_fd, UI_SET_EVBIT, EV_KEY as libc::c_ulong).unwrap();
        ioctl_ok(sim_fd, UI_SET_EVBIT, EV_ABS as libc::c_ulong).unwrap();
        ioctl_ok(sim_fd, UI_SET_EVBIT, EV_FF as libc::c_ulong).unwrap();
        ioctl_ok(sim_fd, UI_SET_FFBIT, FF_RUMBLE as libc::c_ulong).unwrap();
        for key in [
            BTN_SOUTH,
            BTN_EAST,
            BTN_WEST,
            BTN_NORTH,
            BTN_TL,
            BTN_TR,
            BTN_SELECT,
            BTN_START,
            BTN_MODE,
            BTN_THUMBL,
            BTN_THUMBR,
        ] {
            ioctl_ok(sim_fd, UI_SET_KEYBIT, key as libc::c_ulong).unwrap();
        }
        setup_abs(sim_fd, ABS_X, -32768, 32767, 0, 0).unwrap();
        setup_abs(sim_fd, ABS_Y, -32768, 32767, 0, 0).unwrap();
        setup_abs(sim_fd, ABS_RX, -32768, 32767, 0, 0).unwrap();
        setup_abs(sim_fd, ABS_RY, -32768, 32767, 0, 0).unwrap();
        setup_abs(sim_fd, ABS_Z, 0, 255, 0, 0).unwrap();
        setup_abs(sim_fd, ABS_RZ, 0, 255, 0, 0).unwrap();
        setup_abs(sim_fd, ABS_HAT0X, -1, 1, 0, 0).unwrap();
        setup_abs(sim_fd, ABS_HAT0Y, -1, 1, 0, 0).unwrap();

        let mut name_buf = [0 as libc::c_char; UINPUT_MAX_NAME_SIZE];
        for (dst, &b) in name_buf.iter_mut().zip(sim_name.as_bytes()) {
            *dst = b as libc::c_char;
        }
        let setup = UinputSetup {
            id: libc::input_id {
                bustype: BUS_USB,
                vendor: XBOX360_VENDOR,
                product: XBOX360_PRODUCT,
                version: XBOX360_VERSION,
            },
            name: name_buf,
            ff_effects_max: 16,
        };
        assert!(unsafe { libc::ioctl(sim_fd, UI_DEV_SETUP, &setup) } >= 0);
        ioctl_ok(sim_fd, UI_DEV_CREATE, 0).unwrap();

        struct DestroySim(File);
        impl Drop for DestroySim {
            fn drop(&mut self) {
                unsafe {
                    libc::ioctl(self.0.as_raw_fd(), UI_DEV_DESTROY);
                }
            }
        }
        let sim_dev = Some(DestroySim(sim_file));

        // Wait briefly for udev to apply uaccess ACL on /dev/input/eventN.
        let mut dev_readable = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Ok(entries) = std::fs::read_dir("/sys/class/input") {
                for e in entries.flatten() {
                    let fname = e.file_name();
                    let Some(fname) = fname.to_str() else { continue };
                    if !fname.starts_with("event") {
                        continue;
                    }
                    if std::fs::read_to_string(e.path().join("device/name"))
                        .is_ok_and(|n| n.trim() == sim_name)
                    {
                        let dev_path = format!("/dev/input/{fname}");
                        if OpenOptions::new().read(true).write(true).open(&dev_path).is_ok() {
                            dev_readable = true;
                            break;
                        }
                    }
                }
            }
            if dev_readable {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if !dev_readable {
            eprintln!("udev did not grant R/W ACL on simulated joystick; skipping evdev e2e test");
            return;
        }

        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel::<ClientMessage>(64);
        let viewer_mgr = ViewerGamepadManager::start(cmd_tx, true).unwrap();
        let mut host_mgr = HostGamepadManager::default();

        // 1. Wait for ViewerGamepadManager to discover our simulated physical gamepad
        // (ignoring any real physical controllers already plugged into the test machine).
        let mut sim_slot = None;
        let wait_connect = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < wait_connect && sim_slot.is_none() {
            while let Ok(msg) = cmd_rx.try_recv() {
                if let ClientMessage::Input(ref inp) = msg
                    && let Input::GamepadConnect { slot, name } = inp
                    && name == &sim_name
                {
                    host_mgr.handle_input(inp);
                    sim_slot = Some(*slot);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let slot = sim_slot.expect("ViewerGamepadManager did not detect simulated gamepad");
        assert!(host_mgr.has_active());

        // 2. Inject real physical button + stick + trigger events into kernel evdev.
        let f = &sim_dev.as_ref().unwrap().0;
        write_events(
            f,
            &[
                ev(EV_KEY, BTN_SOUTH, 1),
                ev(EV_ABS, ABS_X, 20_000),
                ev(EV_ABS, ABS_RZ, 220),
                ev(EV_SYN, SYN_REPORT, 0),
            ],
        )
        .unwrap();

        let mut saw_state = false;
        let wait_state = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < wait_state && !saw_state {
            while let Ok(msg) = cmd_rx.try_recv() {
                if let ClientMessage::Input(ref inp) = msg
                    && let Input::GamepadState {
                        slot: s,
                        buttons,
                        lx,
                        rt,
                        ..
                    } = *inp
                    && s == slot
                {
                    host_mgr.handle_input(inp);
                    if (buttons & btn::A) != 0 && lx == 20_000 && rt == 220 {
                        saw_state = true;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(saw_state, "ViewerGamepadManager did not forward evdev state");

        // 3. Send host -> viewer FF_RUMBLE and verify it arrives on the simulated device's uinput fd!
        viewer_mgr.rumble(slot, 40_000, 10_000);
        let mut sim_rumble = RumbleTable::default();
        let mut saw_rumble = None;
        let wait_rumble = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let fd = sim_dev.as_ref().unwrap().0.as_raw_fd();
        let mut raw: libc::input_event = unsafe { std::mem::zeroed() };
        while std::time::Instant::now() < wait_rumble && saw_rumble.is_none() {
            let n = unsafe {
                libc::read(
                    fd,
                    (&mut raw as *mut libc::input_event).cast(),
                    std::mem::size_of::<libc::input_event>(),
                )
            };
            if n == std::mem::size_of::<libc::input_event>() as isize {
                match raw.type_ {
                    EV_UINPUT if raw.code == UI_FF_UPLOAD => {
                        let mut up: UinputFfUpload = unsafe { std::mem::zeroed() };
                        up.request_id = raw.value as u32;
                        if unsafe { libc::ioctl(fd, UI_BEGIN_FF_UPLOAD, &mut up) } >= 0 {
                            if up.effect.effect_type == FF_RUMBLE {
                                let r = unsafe { up.effect.u.rumble };
                                sim_rumble.upload(up.effect.id, r.strong_magnitude, r.weak_magnitude);
                            }
                            up.retval = 0;
                            let _ = unsafe { libc::ioctl(fd, UI_END_FF_UPLOAD, &up) };
                        }
                    }
                    EV_FF => {
                        if let Some(mags) = sim_rumble.play(raw.code as i16, raw.value)
                            && mags == (40_000, 10_000)
                        {
                            saw_rumble = Some(mags);
                        }
                    }
                    _ => {}
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        }
        assert_eq!(
            saw_rumble,
            Some((40_000, 10_000)),
            "FF_RUMBLE did not round-trip to simulated physical gamepad"
        );

        // 4. Unplug simulated physical gamepad -> verify GamepadDisconnect emitted & host tears down.
        drop(sim_dev);
        let mut saw_disconnect = false;
        let wait_disc = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < wait_disc && !saw_disconnect {
            while let Ok(msg) = cmd_rx.try_recv() {
                if let ClientMessage::Input(ref inp) = msg
                    && matches!(inp, Input::GamepadDisconnect { slot: s } if *s == slot)
                {
                    host_mgr.handle_input(inp);
                    saw_disconnect = true;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            saw_disconnect,
            "ViewerGamepadManager did not emit GamepadDisconnect on unplug"
        );
        drop(viewer_mgr);
        assert!(!host_mgr.has_active());
    }
}
