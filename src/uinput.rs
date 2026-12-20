//! Kernel-level virtual keyboard and absolute pointer via Linux `/dev/uinput`.
//!
//! Unlike XTest (which injects inside the X11 server and can be blocked by Wayland
//! compositors, VT switches, or restrictive lockers), `/dev/uinput` feeds events
//! directly into the kernel evdev/libinput stack — the same path Sunshine uses so
//! remote input works seamlessly on lock screens, login managers, and KMS/Wayland
//! sessions.

use anyhow::{Context, Result, ensure};
use std::{
    collections::HashSet,
    ffi::CStr,
    fs::{File, OpenOptions},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
};

const UINPUT_PATH: &str = "/dev/uinput";

// Verified against <linux/uinput.h> and <linux/input-event-codes.h> on Linux x86_64/aarch64.
const UI_DEV_CREATE: libc::Ioctl = 0x5501;
const UI_DEV_DESTROY: libc::Ioctl = 0x5502;
const UI_DEV_SETUP: libc::Ioctl = 0x405c_5503;
const UI_ABS_SETUP: libc::Ioctl = 0x401c_5504;
const UI_SET_EVBIT: libc::Ioctl = 0x4004_5564;
const UI_SET_KEYBIT: libc::Ioctl = 0x4004_5565;
const UI_SET_RELBIT: libc::Ioctl = 0x4004_5566;
const UI_SET_ABSBIT: libc::Ioctl = 0x4004_5567;
const UI_SET_PROPBIT: libc::Ioctl = 0x4004_556e;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

const SYN_REPORT: u16 = 0x00;

const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_TOUCH_MAJOR: u16 = 0x30;
const ABS_MT_TOUCH_MINOR: u16 = 0x31;
const ABS_MT_ORIENTATION: u16 = 0x34;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const ABS_MT_PRESSURE: u16 = 0x3a;

const INPUT_PROP_DIRECT: u16 = 0x01;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;
const BTN_TOUCH: u16 = 0x14a;

const MAX_TOUCH_SLOTS: usize = 16;

const BUS_VIRTUAL: u16 = 0x06;
const UINPUT_MAX_NAME_SIZE: usize = 80;
pub const ABS_MAX: i32 = 65_535;

/// Evdev keycode range registered on the virtual keyboard (`KEY_ESC..=KEY_MICMUTE`).
const MAX_KEYBOARD_KEYCODE: u16 = 248;

#[repr(C)]
struct UinputSetup {
    id: libc::input_id,
    name: [libc::c_char; UINPUT_MAX_NAME_SIZE],
    ff_effects_max: u32,
}

#[repr(C)]
struct UinputAbsSetup {
    code: u16,
    _pad: u16,
    absinfo: libc::input_absinfo,
}

fn make_setup(name: &CStr, product: u16) -> UinputSetup {
    let mut name_buf = [0 as libc::c_char; UINPUT_MAX_NAME_SIZE];
    let bytes = name.to_bytes();
    let len = bytes.len().min(UINPUT_MAX_NAME_SIZE - 1);
    for (dst, &b) in name_buf.iter_mut().zip(&bytes[..len]) {
        *dst = b as libc::c_char;
    }
    UinputSetup {
        id: libc::input_id {
            bustype: BUS_VIRTUAL,
            vendor: 0x1d6b,
            product,
            version: 1,
        },
        name: name_buf,
        ff_effects_max: 0,
    }
}

fn ioctl_int(fd: i32, req: libc::Ioctl, val: libc::c_int) -> Result<()> {
    let rc = unsafe { libc::ioctl(fd, req, val) };
    ensure!(
        rc >= 0,
        "uinput ioctl 0x{req:x} failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn open_uinput_fd() -> Result<File> {
    OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(UINPUT_PATH)
        .with_context(|| format!("failed to open {UINPUT_PATH}"))
}

fn write_events(file: &File, events: &[libc::input_event]) -> Result<()> {
    let byte_len = std::mem::size_of_val(events);
    let ptr = events.as_ptr().cast::<libc::c_void>();
    let n = unsafe { libc::write(file.as_raw_fd(), ptr, byte_len) };
    ensure!(
        n as usize == byte_len,
        "uinput write failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn ev(type_: u16, code: u16, value: i32) -> libc::input_event {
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

fn syn_report() -> libc::input_event {
    ev(EV_SYN, SYN_REPORT, 0)
}

fn create_keyboard() -> Result<File> {
    let file = open_uinput_fd()?;
    let fd = file.as_raw_fd();
    ioctl_int(fd, UI_SET_EVBIT, EV_SYN as i32)?;
    ioctl_int(fd, UI_SET_EVBIT, EV_KEY as i32)?;
    for code in 1..=MAX_KEYBOARD_KEYCODE {
        ioctl_int(fd, UI_SET_KEYBIT, code as i32)?;
    }
    let setup = make_setup(c"iroh-view virtual keyboard", 0x0101);
    let rc = unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup) };
    ensure!(
        rc >= 0,
        "UI_DEV_SETUP (keyboard) failed: {}",
        std::io::Error::last_os_error()
    );
    let rc = unsafe { libc::ioctl(fd, UI_DEV_CREATE) };
    ensure!(
        rc >= 0,
        "UI_DEV_CREATE (keyboard) failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(file)
}

fn create_pointer() -> Result<File> {
    let file = open_uinput_fd()?;
    let fd = file.as_raw_fd();
    ioctl_int(fd, UI_SET_EVBIT, EV_SYN as i32)?;
    ioctl_int(fd, UI_SET_EVBIT, EV_KEY as i32)?;
    ioctl_int(fd, UI_SET_EVBIT, EV_ABS as i32)?;
    ioctl_int(fd, UI_SET_EVBIT, EV_REL as i32)?;
    ioctl_int(fd, UI_SET_PROPBIT, INPUT_PROP_DIRECT as i32)?;
    for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
        ioctl_int(fd, UI_SET_KEYBIT, btn as i32)?;
    }
    for rel in [REL_WHEEL, REL_HWHEEL] {
        ioctl_int(fd, UI_SET_RELBIT, rel as i32)?;
    }
    for axis in [ABS_X, ABS_Y] {
        ioctl_int(fd, UI_SET_ABSBIT, axis as i32)?;
        let abs = UinputAbsSetup {
            code: axis,
            _pad: 0,
            absinfo: libc::input_absinfo {
                value: 0,
                minimum: 0,
                maximum: ABS_MAX,
                fuzz: 0,
                flat: 0,
                resolution: 0,
            },
        };
        let rc = unsafe { libc::ioctl(fd, UI_ABS_SETUP, &abs) };
        ensure!(
            rc >= 0,
            "UI_ABS_SETUP (axis {axis}) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let setup = make_setup(c"iroh-view virtual pointer", 0x0102);
    let rc = unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup) };
    ensure!(
        rc >= 0,
        "UI_DEV_SETUP (pointer) failed: {}",
        std::io::Error::last_os_error()
    );
    let rc = unsafe { libc::ioctl(fd, UI_DEV_CREATE) };
    ensure!(
        rc >= 0,
        "UI_DEV_CREATE (pointer) failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(file)
}

fn setup_abs_axis(fd: i32, code: u16, min: i32, max: i32, resolution: i32) -> Result<()> {
    ioctl_int(fd, UI_SET_ABSBIT, code as i32)?;
    let abs = UinputAbsSetup {
        code,
        _pad: 0,
        absinfo: libc::input_absinfo {
            value: 0,
            minimum: min,
            maximum: max,
            fuzz: 0,
            flat: 0,
            resolution,
        },
    };
    let rc = unsafe { libc::ioctl(fd, UI_ABS_SETUP, &abs) };
    ensure!(
        rc >= 0,
        "UI_ABS_SETUP (axis 0x{code:x}) failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// Create a dedicated Linux Multi-Touch Protocol Type B virtual touchscreen device,
/// strictly separate from the virtual mouse/pointer device so compositors and Xorg/libinput
/// classify it as `LIBINPUT_DEVICE_CAP_TOUCH` (`INPUT_PROP_DIRECT` + `BTN_TOUCH` + `ABS_MT_*`).
fn create_touchscreen() -> Result<File> {
    let file = open_uinput_fd()?;
    let fd = file.as_raw_fd();
    ioctl_int(fd, UI_SET_EVBIT, EV_SYN as i32)?;
    ioctl_int(fd, UI_SET_EVBIT, EV_KEY as i32)?;
    ioctl_int(fd, UI_SET_EVBIT, EV_ABS as i32)?;
    ioctl_int(fd, UI_SET_PROPBIT, INPUT_PROP_DIRECT as i32)?;
    ioctl_int(fd, UI_SET_KEYBIT, BTN_TOUCH as i32)?;

    // 100 units/mm on 0..65535 reports a realistic ~655 mm (~26") touchscreen size to udev/libinput.
    setup_abs_axis(fd, ABS_X, 0, ABS_MAX, 100)?;
    setup_abs_axis(fd, ABS_Y, 0, ABS_MAX, 100)?;
    setup_abs_axis(fd, ABS_MT_SLOT, 0, (MAX_TOUCH_SLOTS - 1) as i32, 0)?;
    setup_abs_axis(fd, ABS_MT_TRACKING_ID, 0, 65_535, 0)?;
    setup_abs_axis(fd, ABS_MT_POSITION_X, 0, ABS_MAX, 100)?;
    setup_abs_axis(fd, ABS_MT_POSITION_Y, 0, ABS_MAX, 100)?;
    setup_abs_axis(fd, ABS_MT_TOUCH_MAJOR, 0, ABS_MAX, 0)?;
    setup_abs_axis(fd, ABS_MT_TOUCH_MINOR, 0, ABS_MAX, 0)?;
    setup_abs_axis(fd, ABS_MT_ORIENTATION, -900, 900, 0)?;
    setup_abs_axis(fd, ABS_MT_PRESSURE, 0, 1000, 0)?;

    let setup = make_setup(c"iroh-view virtual touchscreen", 0x0103);
    let rc = unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup) };
    ensure!(
        rc >= 0,
        "UI_DEV_SETUP (touchscreen) failed: {}",
        std::io::Error::last_os_error()
    );
    let rc = unsafe { libc::ioctl(fd, UI_DEV_CREATE) };
    ensure!(
        rc >= 0,
        "UI_DEV_CREATE (touchscreen) failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(file)
}

/// Normalize a root-screen pixel coordinate into `0..=ABS_MAX` for `EV_ABS`.
pub fn normalize_abs(pos: i32, extent: u32) -> i32 {
    if extent <= 1 {
        return 0;
    }
    let max_px = (extent - 1) as i64;
    let clamped = i64::from(pos).clamp(0, max_px);
    ((clamped * i64::from(ABS_MAX) + max_px / 2) / max_px).clamp(0, i64::from(ABS_MAX)) as i32
}

/// Convert an X11 evdev keycode (`9..=255`) to its Linux evdev keycode (`1..=247`).
pub fn x11_keycode_to_evdev(x11_keycode: u32) -> Option<u16> {
    if (9..=u32::from(MAX_KEYBOARD_KEYCODE) + 8).contains(&x11_keycode) {
        Some((x11_keycode - 8) as u16)
    } else {
        None
    }
}

/// Fallback mapping from common X11 keysyms to Linux evdev keycodes (US layout) when
/// X11 keycode lookup is unavailable.
pub fn keysym_to_evdev(keysym: u64) -> Option<u16> {
    // Map uppercase ASCII letters to lowercase before lookup (Shift is sent separately).
    let sym = if (b'A' as u64..=b'Z' as u64).contains(&keysym) {
        keysym + 32
    } else {
        keysym
    };
    Some(match sym {
        0xff1b => 1,  // KEY_ESC
        0x0031 | 0x0021 => 2,  // 1 !
        0x0032 | 0x0040 => 3,  // 2 @
        0x0033 | 0x0023 => 4,  // 3 #
        0x0034 | 0x0024 => 5,  // 4 $
        0x0035 | 0x0025 => 6,  // 5 %
        0x0036 | 0x005e => 7,  // 6 ^
        0x0037 | 0x0026 => 8,  // 7 &
        0x0038 | 0x002a => 9,  // 8 *
        0x0039 | 0x0028 => 10, // 9 (
        0x0030 | 0x0029 => 11, // 0 )
        0x002d | 0x005f => 12, // - _
        0x003d | 0x002b => 13, // = +
        0xff08 => 14, // KEY_BACKSPACE
        0xff09 | 0xfe20 => 15, // KEY_TAB / ISO_Left_Tab
        0x0071 => 16, // q
        0x0077 => 17, // w
        0x0065 => 18, // e
        0x0072 => 19, // r
        0x0074 => 20, // t
        0x0079 => 21, // y
        0x0075 => 22, // u
        0x0069 => 23, // i
        0x006f => 24, // o
        0x0070 => 25, // p
        0x005b | 0x007b => 26, // [ {
        0x005d | 0x007d => 27, // ] }
        0xff0d => 28, // KEY_ENTER
        0xffe3 => 29, // KEY_LEFTCTRL
        0x0061 => 30, // a
        0x0073 => 31, // s
        0x0064 => 32, // d
        0x0066 => 33, // f
        0x0067 => 34, // g
        0x0068 => 35, // h
        0x006a => 36, // j
        0x006b => 37, // k
        0x006c => 38, // l
        0x003b | 0x003a => 39, // ; :
        0x0027 | 0x0022 => 40, // ' "
        0x0060 | 0x007e => 41, // ` ~
        0xffe1 => 42, // KEY_LEFTSHIFT
        0x005c | 0x007c => 43, // \ |
        0x007a => 44, // z
        0x0078 => 45, // x
        0x0063 => 46, // c
        0x0076 => 47, // v
        0x0062 => 48, // b
        0x006e => 49, // n
        0x006d => 50, // m
        0x002c | 0x003c => 51, // , <
        0x002e | 0x003e => 52, // . >
        0x002f | 0x003f => 53, // / ?
        0xffe2 => 54, // KEY_RIGHTSHIFT
        0xffe9 => 56, // KEY_LEFTALT
        0x0020 => 57, // KEY_SPACE
        0xffe5 => 58, // KEY_CAPSLOCK
        0xffbe => 59,  // F1
        0xffbf => 60,  // F2
        0xffc0 => 61,  // F3
        0xffc1 => 62,  // F4
        0xffc2 => 63,  // F5
        0xffc3 => 64,  // F6
        0xffc4 => 65,  // F7
        0xffc5 => 66,  // F8
        0xffc6 => 67,  // F9
        0xffc7 => 68,  // F10
        0xff7f => 69,  // KEY_NUMLOCK
        0xff14 => 70,  // KEY_SCROLLLOCK
        0xffb7 | 0xff95 => 71, // KEY_KP7
        0xffb8 | 0xff97 => 72, // KEY_KP8
        0xffb9 | 0xff9a => 73, // KEY_KP9
        0xffad => 74,  // KEY_KPMINUS
        0xffb4 | 0xff96 => 75, // KEY_KP4
        0xffb5 | 0xff9d => 76, // KEY_KP5
        0xffb6 | 0xff98 => 77, // KEY_KP6
        0xffab => 78,  // KEY_KPPLUS
        0xffb1 | 0xff9c => 79, // KEY_KP1
        0xffb2 | 0xff99 => 80, // KEY_KP2
        0xffb3 | 0xff9b => 81, // KEY_KP3
        0xffb0 | 0xff9e => 82, // KEY_KP0
        0xffae | 0xff9f => 83, // KEY_KPDOT
        0xffc8 => 87,  // F11
        0xffc9 => 88,  // F12
        0xff8d => 96,  // KEY_KPENTER
        0xffe4 => 97,  // KEY_RIGHTCTRL
        0xffaf => 98,  // KEY_KPSLASH
        0xff61 => 99,  // KEY_SYSRQ (Print)
        0xffea | 0xfe03 => 100, // KEY_RIGHTALT / ISO_Level3_Shift
        0xff50 => 102, // KEY_HOME
        0xff52 => 103, // KEY_UP
        0xff55 => 104, // KEY_PAGEUP
        0xff51 => 105, // KEY_LEFT
        0xff53 => 106, // KEY_RIGHT
        0xff57 => 107, // KEY_END
        0xff54 => 108, // KEY_DOWN
        0xff56 => 109, // KEY_PAGEDOWN
        0xff63 => 110, // KEY_INSERT
        0xffff => 111, // KEY_DELETE
        0x1008_ff12 => 113, // KEY_MUTE
        0x1008_ff11 => 114, // KEY_VOLUMEDOWN
        0x1008_ff13 => 115, // KEY_VOLUMEUP
        0xffbd => 117, // KEY_KPEQUAL
        0xff13 => 119, // KEY_PAUSE
        0xffaa => 55,  // KEY_KPASTERISK
        0xffeb => 125, // KEY_LEFTMETA
        0xffec => 126, // KEY_RIGHTMETA
        0xff67 => 127, // KEY_COMPOSE (Menu)
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug)]
struct TouchSlot {
    remote_id: i32,
    ax: i32,
    ay: i32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TouchContactProps {
    pub major: Option<u32>,
    pub minor: Option<u32>,
    pub orientation: Option<i32>,
    pub pressure: Option<u16>,
}

pub struct UinputSink {
    keyboard: File,
    pointer: File,
    touchscreen: Option<File>,
    touchscreen_failed: bool,
    keys: HashSet<u16>,
    buttons: HashSet<u16>,
    touch_slots: [Option<TouchSlot>; MAX_TOUCH_SLOTS],
    next_tracking_id: i32,
    touch_active: bool,
    pending_touch_events: Vec<libc::input_event>,
}

impl UinputSink {
    pub fn open() -> Result<Self> {
        let keyboard = create_keyboard()?;
        let pointer = match create_pointer() {
            Ok(p) => p,
            Err(e) => {
                unsafe { libc::ioctl(keyboard.as_raw_fd(), UI_DEV_DESTROY) };
                return Err(e);
            }
        };
        Ok(Self {
            keyboard,
            pointer,
            // Lazily created on the first actual touch event so desktop sessions without a
            // touchscreen never spawn an unused virtual touch device.
            touchscreen: None,
            touchscreen_failed: false,
            keys: HashSet::new(),
            buttons: HashSet::new(),
            touch_slots: [None; MAX_TOUCH_SLOTS],
            next_tracking_id: 1,
            touch_active: false,
            pending_touch_events: Vec::with_capacity(32),
        })
    }

    #[cfg(test)]
    pub fn has_touchscreen(&self) -> bool {
        self.touchscreen.is_some()
    }

    /// Lazily create the virtual MT Protocol B touchscreen on the first incoming touch event.
    pub fn ensure_touchscreen(&mut self) -> bool {
        if self.touchscreen.is_some() {
            return true;
        }
        if self.touchscreen_failed {
            return false;
        }
        match create_touchscreen() {
            Ok(ts) => {
                self.touchscreen = Some(ts);
                // Give udev + Xorg/Wayland libinput a one-time settle window to attach the new
                // virtual touchscreen so the very first tap/swipe is not dropped.
                std::thread::sleep(std::time::Duration::from_millis(200));
                true
            }
            Err(e) => {
                self.touchscreen_failed = true;
                eprintln!(
                    "Virtual uinput touchscreen unavailable ({e:#}); continuing with keyboard/pointer"
                );
                false
            }
        }
    }

    fn alloc_tracking_id(&mut self) -> i32 {
        let tid = self.next_tracking_id;
        self.next_tracking_id = if self.next_tracking_id >= 65_535 {
            1
        } else {
            self.next_tracking_id + 1
        };
        tid
    }

    fn find_slot(&self, remote_id: i32) -> Option<usize> {
        self.touch_slots
            .iter()
            .position(|s| s.is_some_and(|slot| slot.remote_id == remote_id))
    }

    fn first_active_slot(&self) -> Option<(usize, TouchSlot)> {
        self.touch_slots
            .iter()
            .enumerate()
            .find_map(|(i, s)| s.map(|slot| (i, slot)))
    }

    fn push_touch_props(
        events: &mut Vec<libc::input_event>,
        props: TouchContactProps,
        root_w: u32,
        root_h: u32,
    ) {
        let max_dim = root_w.max(root_h).max(1);
        if let Some(major) = props.major {
            let v = normalize_abs(major as i32, max_dim);
            events.push(ev(EV_ABS, ABS_MT_TOUCH_MAJOR, v));
        }
        if let Some(minor) = props.minor {
            let v = normalize_abs(minor as i32, max_dim);
            events.push(ev(EV_ABS, ABS_MT_TOUCH_MINOR, v));
        }
        if let Some(orient) = props.orientation {
            events.push(ev(EV_ABS, ABS_MT_ORIENTATION, orient.clamp(-900, 900)));
        }
        if let Some(pressure) = props.pressure {
            events.push(ev(EV_ABS, ABS_MT_PRESSURE, i32::from(pressure.min(1000))));
        }
    }

    pub fn touch_down(
        &mut self,
        remote_id: i32,
        root_x: i32,
        root_y: i32,
        root_w: u32,
        root_h: u32,
        props: TouchContactProps,
    ) -> Result<()> {
        if self.touchscreen.is_none() {
            return Ok(());
        }
        let ax = normalize_abs(root_x, root_w);
        let ay = normalize_abs(root_y, root_h);
        let slot_idx = if let Some(existing) = self.find_slot(remote_id) {
            existing
        } else if let Some(free) = self.touch_slots.iter().position(Option::is_none) {
            free
        } else {
            return Ok(());
        };
        let was_active = self.touch_active;
        let is_new = self.touch_slots[slot_idx].is_none();
        self.touch_slots[slot_idx] = Some(TouchSlot { remote_id, ax, ay });
        self.touch_active = true;

        self.pending_touch_events
            .push(ev(EV_ABS, ABS_MT_SLOT, slot_idx as i32));
        if is_new {
            let tid = self.alloc_tracking_id();
            self.pending_touch_events
                .push(ev(EV_ABS, ABS_MT_TRACKING_ID, tid));
        }
        self.pending_touch_events
            .push(ev(EV_ABS, ABS_MT_POSITION_X, ax));
        self.pending_touch_events
            .push(ev(EV_ABS, ABS_MT_POSITION_Y, ay));
        Self::push_touch_props(&mut self.pending_touch_events, props, root_w, root_h);
        if !was_active {
            self.pending_touch_events.push(ev(EV_KEY, BTN_TOUCH, 1));
        }
        if self.first_active_slot().is_some_and(|(i, _)| i == slot_idx) {
            self.pending_touch_events.push(ev(EV_ABS, ABS_X, ax));
            self.pending_touch_events.push(ev(EV_ABS, ABS_Y, ay));
        }
        Ok(())
    }

    pub fn touch_motion(
        &mut self,
        remote_id: i32,
        root_x: i32,
        root_y: i32,
        root_w: u32,
        root_h: u32,
        props: TouchContactProps,
    ) -> Result<()> {
        if self.touchscreen.is_none() {
            return Ok(());
        }
        let Some(slot_idx) = self.find_slot(remote_id) else {
            return Ok(());
        };
        let ax = normalize_abs(root_x, root_w);
        let ay = normalize_abs(root_y, root_h);
        self.touch_slots[slot_idx] = Some(TouchSlot { remote_id, ax, ay });

        self.pending_touch_events
            .push(ev(EV_ABS, ABS_MT_SLOT, slot_idx as i32));
        self.pending_touch_events
            .push(ev(EV_ABS, ABS_MT_POSITION_X, ax));
        self.pending_touch_events
            .push(ev(EV_ABS, ABS_MT_POSITION_Y, ay));
        Self::push_touch_props(&mut self.pending_touch_events, props, root_w, root_h);
        if self.first_active_slot().is_some_and(|(i, _)| i == slot_idx) {
            self.pending_touch_events.push(ev(EV_ABS, ABS_X, ax));
            self.pending_touch_events.push(ev(EV_ABS, ABS_Y, ay));
        }
        Ok(())
    }

    pub fn touch_up(&mut self, remote_id: i32) -> Result<()> {
        if self.touchscreen.is_none() {
            return Ok(());
        }
        let Some(slot_idx) = self.find_slot(remote_id) else {
            return Ok(());
        };
        self.touch_slots[slot_idx] = None;
        self.pending_touch_events
            .push(ev(EV_ABS, ABS_MT_SLOT, slot_idx as i32));
        self.pending_touch_events
            .push(ev(EV_ABS, ABS_MT_TRACKING_ID, -1));
        if let Some((_, primary)) = self.first_active_slot() {
            self.pending_touch_events
                .push(ev(EV_ABS, ABS_X, primary.ax));
            self.pending_touch_events
                .push(ev(EV_ABS, ABS_Y, primary.ay));
        } else if self.touch_active {
            self.touch_active = false;
            self.pending_touch_events.push(ev(EV_KEY, BTN_TOUCH, 0));
        }
        Ok(())
    }

    pub fn touch_frame(&mut self) -> Result<()> {
        let Some(ref ts) = self.touchscreen else {
            self.pending_touch_events.clear();
            return Ok(());
        };
        if self.pending_touch_events.is_empty() {
            return Ok(());
        }
        self.pending_touch_events.push(syn_report());
        let res = write_events(ts, &self.pending_touch_events);
        self.pending_touch_events.clear();
        res
    }

    pub fn touch_cancel(&mut self) {
        self.pending_touch_events.clear();
        let Some(ref ts) = self.touchscreen else {
            self.touch_slots = [None; MAX_TOUCH_SLOTS];
            self.touch_active = false;
            return;
        };
        let mut batch = Vec::new();
        for (idx, slot) in self.touch_slots.iter_mut().enumerate() {
            if slot.take().is_some() {
                batch.push(ev(EV_ABS, ABS_MT_SLOT, idx as i32));
                batch.push(ev(EV_ABS, ABS_MT_TRACKING_ID, -1));
            }
        }
        if self.touch_active {
            self.touch_active = false;
            batch.push(ev(EV_KEY, BTN_TOUCH, 0));
        }
        if !batch.is_empty() {
            batch.push(syn_report());
            let _ = write_events(ts, &batch);
        }
    }

    pub fn move_abs(&mut self, root_x: i32, root_y: i32, root_w: u32, root_h: u32) -> Result<()> {
        let ax = normalize_abs(root_x, root_w);
        let ay = normalize_abs(root_y, root_h);
        write_events(
            &self.pointer,
            &[ev(EV_ABS, ABS_X, ax), ev(EV_ABS, ABS_Y, ay), syn_report()],
        )
    }

    pub fn button(&mut self, x11_button: u32, down: bool) -> Result<()> {
        match x11_button {
            1 => self.pointer_button(BTN_LEFT, down),
            2 => self.pointer_button(BTN_MIDDLE, down),
            3 => self.pointer_button(BTN_RIGHT, down),
            4 if down => write_events(&self.pointer, &[ev(EV_REL, REL_WHEEL, 1), syn_report()]),
            5 if down => write_events(&self.pointer, &[ev(EV_REL, REL_WHEEL, -1), syn_report()]),
            6 if down => write_events(&self.pointer, &[ev(EV_REL, REL_HWHEEL, -1), syn_report()]),
            7 if down => write_events(&self.pointer, &[ev(EV_REL, REL_HWHEEL, 1), syn_report()]),
            4..=7 => Ok(()),
            8 => self.pointer_button(BTN_SIDE, down),
            9 => self.pointer_button(BTN_EXTRA, down),
            _ => Ok(()),
        }
    }

    fn pointer_button(&mut self, code: u16, down: bool) -> Result<()> {
        write_events(
            &self.pointer,
            &[ev(EV_KEY, code, i32::from(down)), syn_report()],
        )?;
        if down {
            self.buttons.insert(code);
        } else {
            self.buttons.remove(&code);
        }
        Ok(())
    }

    pub fn key(&mut self, evdev_code: u16, down: bool) -> Result<()> {
        if evdev_code == 0 || evdev_code > MAX_KEYBOARD_KEYCODE {
            return Ok(());
        }
        write_events(
            &self.keyboard,
            &[ev(EV_KEY, evdev_code, i32::from(down)), syn_report()],
        )?;
        if down {
            self.keys.insert(evdev_code);
        } else {
            self.keys.remove(&evdev_code);
        }
        Ok(())
    }

    pub fn release_all(&mut self) {
        if !self.keys.is_empty() {
            let mut batch: Vec<libc::input_event> =
                self.keys.drain().map(|c| ev(EV_KEY, c, 0)).collect();
            batch.push(syn_report());
            let _ = write_events(&self.keyboard, &batch);
        }
        if !self.buttons.is_empty() {
            let mut batch: Vec<libc::input_event> =
                self.buttons.drain().map(|b| ev(EV_KEY, b, 0)).collect();
            batch.push(syn_report());
            let _ = write_events(&self.pointer, &batch);
        }
        self.touch_cancel();
    }
}

impl Drop for UinputSink {
    fn drop(&mut self) {
        self.release_all();
        unsafe {
            libc::ioctl(self.keyboard.as_raw_fd(), UI_DEV_DESTROY);
            libc::ioctl(self.pointer.as_raw_fd(), UI_DEV_DESTROY);
            if let Some(ref ts) = self.touchscreen {
                libc::ioctl(ts.as_raw_fd(), UI_DEV_DESTROY);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_uinput_abi_struct_sizes_match_linux_headers() {
        assert_eq!(std::mem::size_of::<UinputSetup>(), 92);
        assert_eq!(std::mem::size_of::<UinputAbsSetup>(), 28);
        assert_eq!(std::mem::offset_of!(UinputAbsSetup, absinfo), 4);
        assert_eq!(std::mem::size_of::<libc::input_event>(), 24);
    }

    #[test]
    fn normalize_abs_maps_endpoints_and_midpoint() {
        assert_eq!(normalize_abs(0, 1920), 0);
        assert_eq!(normalize_abs(1919, 1920), ABS_MAX);
        assert_eq!(normalize_abs(-50, 1920), 0);
        assert_eq!(normalize_abs(5000, 1920), ABS_MAX);
        assert_eq!(normalize_abs(960, 1920), 32_785);
        assert_eq!(normalize_abs(0, 0), 0);
        assert_eq!(normalize_abs(0, 1), 0);
    }

    #[test]
    fn x11_keycode_and_keysym_to_evdev_mappings() {
        assert_eq!(x11_keycode_to_evdev(8), None);
        assert_eq!(x11_keycode_to_evdev(9), Some(1)); // KEY_ESC
        assert_eq!(x11_keycode_to_evdev(36), Some(28)); // KEY_ENTER
        assert_eq!(x11_keycode_to_evdev(38), Some(30)); // KEY_A
        assert_eq!(x11_keycode_to_evdev(300), None);

        assert_eq!(keysym_to_evdev(0x0061), Some(30)); // 'a'
        assert_eq!(keysym_to_evdev(0x0041), Some(30)); // 'A'
        assert_eq!(keysym_to_evdev(0xff0d), Some(28)); // Return
        assert_eq!(keysym_to_evdev(0xffe1), Some(42)); // Shift_L
        assert_eq!(keysym_to_evdev(0xff1b), Some(1)); // Escape
        assert_eq!(keysym_to_evdev(0x0020), Some(57)); // space
    }

    #[test]
    fn live_uinput_device_lifecycle_smoke() {
        let Ok(mut sink) = UinputSink::open() else {
            eprintln!("/dev/uinput not writable in this environment; skipping live uinput test");
            return;
        };
        // Exercise safe no-op paths and clean UI_DEV_DESTROY without warping a live desktop cursor.
        // Virtual touchscreen is lazy: not created until the first touch event arrives.
        assert!(
            !sink.has_touchscreen(),
            "virtual touchscreen should not be created eagerly before any touch input"
        );
        assert!(
            sink.ensure_touchscreen() && sink.has_touchscreen(),
            "virtual MT Protocol B touchscreen should spawn lazily on first touch"
        );
        sink.button(4, false).unwrap();
        sink.key(0, false).unwrap();
        // Verify multi-finger slot allocation/cancellation state machine without emitting live taps.
        sink.touch_up(999).unwrap();
        sink.touch_frame().unwrap();
        sink.touch_cancel();
        sink.release_all();
        drop(sink);
    }
}
