//! Windows gamepad backends:
//! - Viewer: XInput (`xinput1_4.dll` / `xinput9_1_0.dll`) hotplug polling (up to 4 slots) +
//!   dual-motor rumble via `XInputSetState`, inverting Y axes to match `iroh-view`'s wire format.
//! - Host: Direct native `ViGEmBus` kernel driver IOCTL client (`GUID_DEVINTERFACE_BUSENUM_VIGEM`)
//!   with zero external DLL dependencies — supports up to 4 virtual Xbox 360 controllers AND
//!   live dual-motor rumble feedback via overlapped `IOCTL_XUSB_REQUEST_NOTIFICATION`.
//!   Degrades cleanly without error when ViGEmBus is not installed.

#![cfg(windows)]

use crate::{
    gamepad::{GamepadSnapshot, MAX_GAMEPAD_SLOTS, btn},
    protocol::{ClientMessage, Input},
    win32_keymap::invert_gamepad_y,
};
use anyhow::Result;
use std::{
    collections::VecDeque,
    ffi::c_void,
    mem, ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use windows::{
    Win32::{
        Devices::DeviceAndDriverInstallation::{
            DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
            SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
            SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
        },
        Foundation::{
            CloseHandle, ERROR_IO_PENDING, FreeLibrary, GENERIC_READ, GENERIC_WRITE, GetLastError,
            HANDLE, HMODULE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ,
            FILE_SHARE_WRITE, OPEN_EXISTING,
        },
        System::{
            IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED},
            LibraryLoader::{GetProcAddress, LoadLibraryA},
            Threading::{CreateEventW, ResetEvent, SetEvent, WaitForSingleObject},
        },
        UI::Input::XboxController::{XINPUT_GAMEPAD, XINPUT_STATE, XINPUT_VIBRATION},
    },
    core::{GUID, PCSTR, PCWSTR},
};

// ============================================================================
// Viewer: XInput polling + rumble
// ============================================================================

type FnXInputGetState = unsafe extern "system" fn(u32, *mut XINPUT_STATE) -> u32;
type FnXInputSetState = unsafe extern "system" fn(u32, *const XINPUT_VIBRATION) -> u32;

const ERROR_SUCCESS_U32: u32 = 0;

struct XInputLib {
    module: HMODULE,
    get_state: FnXInputGetState,
    set_state: Option<FnXInputSetState>,
}

unsafe impl Send for XInputLib {}

impl XInputLib {
    fn load() -> Option<Self> {
        for dll in [c"xinput1_4.dll", c"xinput1_3.dll", c"xinput9_1_0.dll"] {
            unsafe {
                if let Ok(module) = LoadLibraryA(PCSTR(dll.as_ptr().cast())) {
                    let gs = GetProcAddress(module, PCSTR(c"XInputGetState".as_ptr().cast()));
                    if let Some(gs) = gs {
                        let ss = GetProcAddress(module, PCSTR(c"XInputSetState".as_ptr().cast()));
                        return Some(Self {
                            module,
                            get_state: mem::transmute(gs),
                            set_state: ss.map(|f| mem::transmute(f)),
                        });
                    }
                    let _ = FreeLibrary(module);
                }
            }
        }
        None
    }
}

impl Drop for XInputLib {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.module);
        }
    }
}

fn xinput_to_snapshot(gp: &XINPUT_GAMEPAD) -> GamepadSnapshot {
    let w = gp.wButtons.0;
    let mut buttons = 0u16;
    if (w & 0x1000) != 0 { buttons |= btn::A; }
    if (w & 0x2000) != 0 { buttons |= btn::B; }
    if (w & 0x4000) != 0 { buttons |= btn::X; }
    if (w & 0x8000) != 0 { buttons |= btn::Y; }
    if (w & 0x0100) != 0 { buttons |= btn::LB; }
    if (w & 0x0200) != 0 { buttons |= btn::RB; }
    if (w & 0x0020) != 0 { buttons |= btn::BACK; }
    if (w & 0x0010) != 0 { buttons |= btn::START; }
    if (w & 0x0040) != 0 { buttons |= btn::LS; }
    if (w & 0x0080) != 0 { buttons |= btn::RS; }
    if (w & 0x0001) != 0 { buttons |= btn::DPAD_UP; }
    if (w & 0x0002) != 0 { buttons |= btn::DPAD_DOWN; }
    if (w & 0x0004) != 0 { buttons |= btn::DPAD_LEFT; }
    if (w & 0x0008) != 0 { buttons |= btn::DPAD_RIGHT; }
    GamepadSnapshot {
        buttons,
        lx: gp.sThumbLX,
        ly: invert_gamepad_y(gp.sThumbLY),
        rx: gp.sThumbRX,
        ry: invert_gamepad_y(gp.sThumbRY),
        lt: gp.bLeftTrigger,
        rt: gp.bRightTrigger,
    }
}

struct WakeEvent(HANDLE);
unsafe impl Send for WakeEvent {}
unsafe impl Sync for WakeEvent {}

impl WakeEvent {
    fn new() -> Result<Self> {
        let h = unsafe { CreateEventW(None, false, false, None)? };
        Ok(Self(h))
    }

    fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    fn wait_ms(&self, ms: u32) {
        unsafe {
            let _ = WaitForSingleObject(self.0, ms);
        }
    }
}

impl Drop for WakeEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub struct ViewerGamepadManager {
    stop: Arc<AtomicBool>,
    focused: Arc<AtomicBool>,
    rumble_queue: Arc<Mutex<VecDeque<(u8, u16, u16)>>>,
    wake: Arc<WakeEvent>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ViewerGamepadManager {
    pub fn start(
        commands: tokio::sync::mpsc::Sender<ClientMessage>,
        initial_focused: bool,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let focused = Arc::new(AtomicBool::new(initial_focused));
        let rumble_queue = Arc::new(Mutex::new(VecDeque::new()));
        let wake = Arc::new(WakeEvent::new()?);

        let stop_t = stop.clone();
        let focused_t = focused.clone();
        let rumble_t = rumble_queue.clone();
        let wake_t = wake.clone();

        let thread = std::thread::Builder::new()
            .name("xinput-gamepad".into())
            .spawn(move || {
                run_xinput_loop(commands, stop_t, focused_t, rumble_t, wake_t);
            })?;

        Ok(Self {
            stop,
            focused,
            rumble_queue,
            wake,
            thread: Some(thread),
        })
    }

    pub fn set_focused(&self, is_focused: bool) {
        if self.focused.swap(is_focused, Ordering::AcqRel) != is_focused {
            self.wake.signal();
        }
    }

    pub fn rumble(&self, slot: u8, strong: u16, weak: u16) {
        if let Ok(mut q) = self.rumble_queue.lock() {
            q.push_back((slot, strong, weak));
        }
        self.wake.signal();
    }
}

impl Drop for ViewerGamepadManager {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.signal();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn run_xinput_loop(
    commands: tokio::sync::mpsc::Sender<ClientMessage>,
    stop: Arc<AtomicBool>,
    focused: Arc<AtomicBool>,
    rumble_queue: Arc<Mutex<VecDeque<(u8, u16, u16)>>>,
    wake: Arc<WakeEvent>,
) {
    let Some(xinput) = XInputLib::load() else {
        return;
    };

    let mut connected = [false; MAX_GAMEPAD_SLOTS];
    let mut last_packet = [0u32; MAX_GAMEPAD_SLOTS];
    let mut last_snap = [GamepadSnapshot::default(); MAX_GAMEPAD_SLOTS];
    let mut was_focused = focused.load(Ordering::Acquire);

    while !stop.load(Ordering::Acquire) {
        let is_focused = focused.load(Ordering::Acquire);
        if was_focused && !is_focused {
            // Neutralize all active pads on focus loss so buttons/sticks never stick.
            for slot in 0..MAX_GAMEPAD_SLOTS {
                if connected[slot] {
                    if let Some(set_state) = xinput.set_state {
                        let zero = XINPUT_VIBRATION {
                            wLeftMotorSpeed: 0,
                            wRightMotorSpeed: 0,
                        };
                        unsafe {
                            let _ = set_state(slot as u32, &zero);
                        }
                    }
                    if last_snap[slot] != GamepadSnapshot::default() {
                        last_snap[slot] = GamepadSnapshot::default();
                        let _ = commands.try_send(ClientMessage::Input(Input::GamepadState {
                            slot: slot as u8,
                            buttons: 0,
                            lx: 0,
                            ly: 0,
                            rx: 0,
                            ry: 0,
                            lt: 0,
                            rt: 0,
                        }));
                    }
                }
            }
        }
        was_focused = is_focused;

        // Apply pending rumble commands
        while let Some((slot, strong, weak)) = rumble_queue.lock().unwrap().pop_front() {
            let idx = usize::from(slot);
            if idx < MAX_GAMEPAD_SLOTS
                && connected[idx]
                && let Some(set_state) = xinput.set_state
            {
                let vib = XINPUT_VIBRATION {
                    wLeftMotorSpeed: if is_focused { strong } else { 0 },
                    wRightMotorSpeed: if is_focused { weak } else { 0 },
                };
                unsafe {
                    let _ = set_state(slot as u32, &vib);
                }
            }
        }

        let mut any_connected = false;
        for slot in 0..MAX_GAMEPAD_SLOTS {
            let mut state = XINPUT_STATE::default();
            let rc = unsafe { (xinput.get_state)(slot as u32, &mut state) };
            if rc == ERROR_SUCCESS_U32 {
                any_connected = true;
                if !connected[slot] {
                    connected[slot] = true;
                    last_packet[slot] = state.dwPacketNumber.wrapping_sub(1);
                    let _ = commands.try_send(ClientMessage::Input(Input::GamepadConnect {
                        slot: slot as u8,
                        name: format!("XInput Controller {}", slot + 1),
                    }));
                }
                if is_focused && state.dwPacketNumber != last_packet[slot] {
                    last_packet[slot] = state.dwPacketNumber;
                    let snap = xinput_to_snapshot(&state.Gamepad);
                    if snap != last_snap[slot] {
                        last_snap[slot] = snap;
                        let _ = commands.try_send(ClientMessage::Input(Input::GamepadState {
                            slot: slot as u8,
                            buttons: snap.buttons,
                            lx: snap.lx,
                            ly: snap.ly,
                            rx: snap.rx,
                            ry: snap.ry,
                            lt: snap.lt,
                            rt: snap.rt,
                        }));
                    }
                }
            } else if connected[slot] {
                connected[slot] = false;
                last_snap[slot] = GamepadSnapshot::default();
                let _ = commands.try_send(ClientMessage::Input(Input::GamepadDisconnect {
                    slot: slot as u8,
                }));
            }
        }

        // Low-CPU polling when idle (500 ms), responsive 125 Hz when a gamepad is plugged in.
        wake.wait_ms(if any_connected { 8 } else { 500 });
    }

    // Stop motors cleanly on shutdown
    if let Some(set_state) = xinput.set_state {
        let zero = XINPUT_VIBRATION {
            wLeftMotorSpeed: 0,
            wRightMotorSpeed: 0,
        };
        for (slot, &is_conn) in connected.iter().enumerate() {
            if is_conn {
                unsafe {
                    let _ = set_state(slot as u32, &zero);
                }
            }
        }
    }
    let _ = Duration::from_millis(0);
}

// ============================================================================
// Host: Direct native ViGEmBus kernel IOCTL virtual Xbox 360 pads + rumble
// ============================================================================

/// `{96E42B22-F5E9-42F8-B043-ED0F932F014F}` — ViGEmBus device interface GUID.
const GUID_DEVINTERFACE_BUSENUM_VIGEM: GUID =
    GUID::from_u128(0x96e4_2b22_f5e9_42f8_b043_ed0f_932f_014f);

const VIGEM_COMMON_VERSION: u32 = 0x0001;
const VIGEM_TARGET_XBOX360_WIRED: u32 = 0;

const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

const FILE_DEVICE_BUS_EXTENDER: u32 = 0x0000_002a;
const METHOD_BUFFERED: u32 = 0;
const FILE_READ_DATA: u32 = 1;
const FILE_WRITE_DATA: u32 = 2;

const IOCTL_VIGEM_PLUGIN_TARGET: u32 = ctl_code(
    FILE_DEVICE_BUS_EXTENDER,
    0x801,
    METHOD_BUFFERED,
    FILE_WRITE_DATA,
);
const IOCTL_VIGEM_UNPLUG_TARGET: u32 = ctl_code(
    FILE_DEVICE_BUS_EXTENDER,
    0x802,
    METHOD_BUFFERED,
    FILE_WRITE_DATA,
);
const IOCTL_VIGEM_CHECK_VERSION: u32 = ctl_code(
    FILE_DEVICE_BUS_EXTENDER,
    0x803,
    METHOD_BUFFERED,
    FILE_WRITE_DATA,
);
const IOCTL_VIGEM_WAIT_DEVICE_READY: u32 = ctl_code(
    FILE_DEVICE_BUS_EXTENDER,
    0x804,
    METHOD_BUFFERED,
    FILE_WRITE_DATA,
);
const IOCTL_XUSB_REQUEST_NOTIFICATION: u32 = ctl_code(
    FILE_DEVICE_BUS_EXTENDER,
    0xA01,
    METHOD_BUFFERED,
    FILE_READ_DATA | FILE_WRITE_DATA,
);
const IOCTL_XUSB_SUBMIT_REPORT: u32 = ctl_code(
    FILE_DEVICE_BUS_EXTENDER,
    0xA02,
    METHOD_BUFFERED,
    FILE_WRITE_DATA,
);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VigemCheckVersion {
    size: u32,
    version: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VigemPluginTarget {
    size: u32,
    serial_no: u32,
    target_type: u32,
    vendor_id: u16,
    product_id: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VigemWaitDeviceReady {
    size: u32,
    serial_no: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VigemUnplugTarget {
    size: u32,
    serial_no: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct XusbReport {
    w_buttons: u16,
    b_left_trigger: u8,
    b_right_trigger: u8,
    s_thumb_lx: i16,
    s_thumb_ly: i16,
    s_thumb_rx: i16,
    s_thumb_ry: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct XusbSubmitReport {
    size: u32,
    serial_no: u32,
    report: XusbReport,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct XusbRequestNotification {
    size: u32,
    serial_no: u32,
    large_motor: u8,
    small_motor: u8,
    led_number: u8,
}

struct VigemBus {
    handle: HANDLE,
}

unsafe impl Send for VigemBus {}

impl VigemBus {
    fn open() -> Option<Self> {
        unsafe {
            let dev_info = SetupDiGetClassDevsW(
                Some(&GUID_DEVINTERFACE_BUSENUM_VIGEM),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
            .ok()?;

            struct DevInfoGuard(windows::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO);
            impl Drop for DevInfoGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = SetupDiDestroyDeviceInfoList(self.0);
                    }
                }
            }
            let _guard = DevInfoGuard(dev_info);

            let mut idx = 0u32;
            loop {
                let mut iface = SP_DEVICE_INTERFACE_DATA {
                    cbSize: mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                    ..Default::default()
                };
                if SetupDiEnumDeviceInterfaces(
                    dev_info,
                    None,
                    &GUID_DEVINTERFACE_BUSENUM_VIGEM,
                    idx,
                    &mut iface,
                )
                .is_err()
                {
                    break;
                }
                idx += 1;

                let mut required = 0u32;
                let _ = SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    &iface,
                    None,
                    0,
                    Some(&mut required),
                    None,
                );
                if required < mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 {
                    continue;
                }

                let mut buf = vec![0u8; required as usize];
                let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
                (*detail).cbSize = mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
                if SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    &iface,
                    Some(detail),
                    required,
                    None,
                    None,
                )
                .is_err()
                {
                    continue;
                }

                let path_ptr = ptr::addr_of!((*detail).DevicePath) as *const u16;
                let Ok(handle) = CreateFileW(
                    PCWSTR(path_ptr),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                    None,
                ) else {
                    continue;
                };
                if handle == INVALID_HANDLE_VALUE {
                    continue;
                }

                let bus = Self { handle };
                let ver = VigemCheckVersion {
                    size: mem::size_of::<VigemCheckVersion>() as u32,
                    version: VIGEM_COMMON_VERSION,
                };
                if bus.ioctl_sync(IOCTL_VIGEM_CHECK_VERSION, &ver) {
                    return Some(bus);
                }
            }
            None
        }
    }

    fn ioctl_sync<T>(&self, code: u32, input: &T) -> bool {
        unsafe {
            let Ok(event) = CreateEventW(None, true, false, None) else {
                return false;
            };
            let mut ov = OVERLAPPED {
                hEvent: event,
                ..Default::default()
            };
            let mut bytes = 0u32;
            let res = DeviceIoControl(
                self.handle,
                code,
                Some((input as *const T).cast::<c_void>()),
                mem::size_of::<T>() as u32,
                None,
                0,
                Some(&mut bytes),
                Some(&mut ov),
            );
            let ok = if res.is_ok() {
                true
            } else if GetLastError() == ERROR_IO_PENDING {
                GetOverlappedResult(self.handle, &ov, &mut bytes, true).is_ok()
            } else {
                false
            };
            let _ = CloseHandle(event);
            ok
        }
    }

    fn plug_x360(&self) -> Option<VigemX360Target> {
        for serial_no in 1u32..=16 {
            let plugin = VigemPluginTarget {
                size: mem::size_of::<VigemPluginTarget>() as u32,
                serial_no,
                target_type: VIGEM_TARGET_XBOX360_WIRED,
                vendor_id: 0x045E,
                product_id: 0x028E,
            };
            if self.ioctl_sync(IOCTL_VIGEM_PLUGIN_TARGET, &plugin) {
                let wait_ready = VigemWaitDeviceReady {
                    size: mem::size_of::<VigemWaitDeviceReady>() as u32,
                    serial_no,
                };
                // Supported since ViGEmBus v1.17; older drivers safely ignore with INVALID_FUNCTION.
                let _ = self.ioctl_sync(IOCTL_VIGEM_WAIT_DEVICE_READY, &wait_ready);
                let mut target = VigemX360Target::new(serial_no)?;
                target.arm_rumble_notification(self.handle);
                return Some(target);
            }
        }
        None
    }

    fn submit_x360(&self, serial_no: u32, report: XusbReport) {
        let req = XusbSubmitReport {
            size: mem::size_of::<XusbSubmitReport>() as u32,
            serial_no,
            report,
        };
        let _ = self.ioctl_sync(IOCTL_XUSB_SUBMIT_REPORT, &req);
    }

    fn unplug(&self, mut target: VigemX360Target) {
        target.cancel_rumble_notification(self.handle);
        let req = VigemUnplugTarget {
            size: mem::size_of::<VigemUnplugTarget>() as u32,
            serial_no: target.serial_no,
        };
        let _ = self.ioctl_sync(IOCTL_VIGEM_UNPLUG_TARGET, &req);
    }
}

impl Drop for VigemBus {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

struct VigemX360Target {
    serial_no: u32,
    rumble_ov: Box<OVERLAPPED>,
    rumble_buf: Box<XusbRequestNotification>,
    rumble_pending: bool,
    last_rumble: (u16, u16),
}

unsafe impl Send for VigemX360Target {}

impl VigemX360Target {
    fn new(serial_no: u32) -> Option<Self> {
        let event = unsafe { CreateEventW(None, true, false, None).ok()? };
        let rumble_ov = Box::new(OVERLAPPED {
            hEvent: event,
            ..Default::default()
        });
        let rumble_buf = Box::new(XusbRequestNotification {
            size: mem::size_of::<XusbRequestNotification>() as u32,
            serial_no,
            large_motor: 0,
            small_motor: 0,
            led_number: 0,
        });
        Some(Self {
            serial_no,
            rumble_ov,
            rumble_buf,
            rumble_pending: false,
            last_rumble: (0, 0),
        })
    }

    fn arm_rumble_notification(&mut self, bus_handle: HANDLE) {
        if self.rumble_pending {
            return;
        }
        unsafe {
            let _ = ResetEvent(self.rumble_ov.hEvent);
            self.rumble_ov.Internal = 0;
            self.rumble_ov.InternalHigh = 0;
            *self.rumble_buf = XusbRequestNotification {
                size: mem::size_of::<XusbRequestNotification>() as u32,
                serial_no: self.serial_no,
                large_motor: 0,
                small_motor: 0,
                led_number: 0,
            };
            let mut bytes = 0u32;
            let buf_ptr = (&mut *self.rumble_buf as *mut XusbRequestNotification).cast::<c_void>();
            let sz = mem::size_of::<XusbRequestNotification>() as u32;
            let res = DeviceIoControl(
                bus_handle,
                IOCTL_XUSB_REQUEST_NOTIFICATION,
                Some(buf_ptr),
                sz,
                Some(buf_ptr),
                sz,
                Some(&mut bytes),
                Some(&mut *self.rumble_ov),
            );
            if res.is_ok() || GetLastError() == ERROR_IO_PENDING {
                self.rumble_pending = true;
            }
        }
    }

    fn poll_rumble(&mut self, bus_handle: HANDLE) -> Vec<(u16, u16)> {
        let mut updates = Vec::new();
        for _ in 0..8 {
            if !self.rumble_pending {
                self.arm_rumble_notification(bus_handle);
                break;
            }
            unsafe {
                if WaitForSingleObject(self.rumble_ov.hEvent, 0) != WAIT_OBJECT_0 {
                    break;
                }
                self.rumble_pending = false;
                let mut bytes = 0u32;
                if GetOverlappedResult(bus_handle, &*self.rumble_ov, &mut bytes, false).is_ok() {
                    let strong = u16::from(self.rumble_buf.large_motor) * 257;
                    let weak = u16::from(self.rumble_buf.small_motor) * 257;
                    if (strong, weak) != self.last_rumble {
                        self.last_rumble = (strong, weak);
                        updates.push((strong, weak));
                    }
                    self.arm_rumble_notification(bus_handle);
                } else {
                    break;
                }
            }
        }
        updates
    }

    fn cancel_rumble_notification(&mut self, bus_handle: HANDLE) {
        if self.rumble_pending {
            unsafe {
                let _ = CancelIoEx(bus_handle, Some(&*self.rumble_ov));
                let mut bytes = 0u32;
                let _ = GetOverlappedResult(bus_handle, &*self.rumble_ov, &mut bytes, true);
            }
            self.rumble_pending = false;
        }
    }
}

impl Drop for VigemX360Target {
    fn drop(&mut self) {
        if !self.rumble_ov.hEvent.is_invalid() && !self.rumble_ov.hEvent.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.rumble_ov.hEvent);
            }
        }
    }
}

fn snapshot_to_xusb(s: GamepadSnapshot) -> XusbReport {
    let mut w = 0u16;
    if (s.buttons & btn::DPAD_UP) != 0 { w |= 0x0001; }
    if (s.buttons & btn::DPAD_DOWN) != 0 { w |= 0x0002; }
    if (s.buttons & btn::DPAD_LEFT) != 0 { w |= 0x0004; }
    if (s.buttons & btn::DPAD_RIGHT) != 0 { w |= 0x0008; }
    if (s.buttons & btn::START) != 0 { w |= 0x0010; }
    if (s.buttons & btn::BACK) != 0 { w |= 0x0020; }
    if (s.buttons & btn::LS) != 0 { w |= 0x0040; }
    if (s.buttons & btn::RS) != 0 { w |= 0x0080; }
    if (s.buttons & btn::LB) != 0 { w |= 0x0100; }
    if (s.buttons & btn::RB) != 0 { w |= 0x0200; }
    if (s.buttons & btn::GUIDE) != 0 { w |= 0x0400; }
    if (s.buttons & btn::A) != 0 { w |= 0x1000; }
    if (s.buttons & btn::B) != 0 { w |= 0x2000; }
    if (s.buttons & btn::X) != 0 { w |= 0x4000; }
    if (s.buttons & btn::Y) != 0 { w |= 0x8000; }
    XusbReport {
        w_buttons: w,
        b_left_trigger: s.lt,
        b_right_trigger: s.rt,
        s_thumb_lx: s.lx,
        s_thumb_ly: invert_gamepad_y(s.ly),
        s_thumb_rx: s.rx,
        s_thumb_ry: invert_gamepad_y(s.ry),
    }
}

#[derive(Default)]
pub struct HostGamepadManager {
    bus: Option<VigemBus>,
    targets: [Option<VigemX360Target>; MAX_GAMEPAD_SLOTS],
    warned_unavailable: bool,
}

unsafe impl Send for HostGamepadManager {}

impl HostGamepadManager {
    pub fn has_active(&self) -> bool {
        self.targets.iter().any(Option::is_some)
    }

    pub fn handle_input(&mut self, input: &Input) -> Option<(u8, u16, u16)> {
        match input {
            Input::GamepadConnect { slot, name } => {
                let idx = usize::from(*slot);
                if idx >= MAX_GAMEPAD_SLOTS || self.targets[idx].is_some() {
                    return None;
                }
                if self.bus.is_none() {
                    self.bus = VigemBus::open();
                }
                let Some(bus) = &self.bus else {
                    if !self.warned_unavailable {
                        self.warned_unavailable = true;
                        eprintln!(
                            "Virtual gamepad unavailable on Windows host \
                             (install ViGEmBus via `winget install ViGEm.ViGEmBus`)"
                        );
                    }
                    return None;
                };
                if let Some(target) = bus.plug_x360() {
                    eprintln!(
                        "Virtual Xbox 360 gamepad connected via ViGEmBus: slot {slot} (serial {}, {name})",
                        target.serial_no
                    );
                    self.targets[idx] = Some(target);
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
                if let (Some(bus), Some(Some(target))) = (&self.bus, self.targets.get(idx)) {
                    let report = snapshot_to_xusb(GamepadSnapshot {
                        buttons: *buttons,
                        lx: *lx,
                        ly: *ly,
                        rx: *rx,
                        ry: *ry,
                        lt: *lt,
                        rt: *rt,
                    });
                    bus.submit_x360(target.serial_no, report);
                }
                None
            }
            Input::GamepadDisconnect { slot } => {
                let idx = usize::from(*slot);
                if let (Some(bus), Some(slot_ref)) = (&self.bus, self.targets.get_mut(idx))
                    && let Some(target) = slot_ref.take()
                {
                    bus.unplug(target);
                    eprintln!("Virtual gamepad disconnected: slot {slot}");
                }
                None
            }
            Input::ReleaseAll => {
                if let Some(bus) = &self.bus {
                    let neutral = XusbReport::default();
                    for target in self.targets.iter().flatten() {
                        bus.submit_x360(target.serial_no, neutral);
                    }
                }
                None
            }
            _ => None,
        }
    }

    pub fn poll_rumble(&mut self) -> Vec<(u8, u16, u16)> {
        let Some(bus) = &self.bus else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (idx, slot_ref) in self.targets.iter_mut().enumerate() {
            if let Some(target) = slot_ref {
                for (strong, weak) in target.poll_rumble(bus.handle) {
                    out.push((idx as u8, strong, weak));
                }
            }
        }
        out
    }
}

impl Drop for HostGamepadManager {
    fn drop(&mut self) {
        if let Some(bus) = &self.bus {
            for slot_ref in &mut self.targets {
                if let Some(target) = slot_ref.take() {
                    bus.unplug(target);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vigem_bus_ioctl_and_struct_abi_match_driver() {
        assert_eq!(IOCTL_VIGEM_PLUGIN_TARGET, 0x002A_A004);
        assert_eq!(IOCTL_VIGEM_UNPLUG_TARGET, 0x002A_A008);
        assert_eq!(IOCTL_VIGEM_CHECK_VERSION, 0x002A_A00C);
        assert_eq!(IOCTL_VIGEM_WAIT_DEVICE_READY, 0x002A_A010);
        assert_eq!(IOCTL_XUSB_REQUEST_NOTIFICATION, 0x002A_E804);
        assert_eq!(IOCTL_XUSB_SUBMIT_REPORT, 0x002A_A808);
        assert_eq!(mem::size_of::<VigemCheckVersion>(), 8);
        assert_eq!(mem::size_of::<VigemPluginTarget>(), 16);
        assert_eq!(mem::size_of::<VigemWaitDeviceReady>(), 8);
        assert_eq!(mem::size_of::<VigemUnplugTarget>(), 8);
        assert_eq!(mem::size_of::<XusbReport>(), 12);
        assert_eq!(mem::size_of::<XusbSubmitReport>(), 20);
        assert_eq!(mem::size_of::<XusbRequestNotification>(), 12);
    }

    #[test]
    fn live_vigem_x360_input_and_rumble_round_trip_when_installed() {
        let Some(xinput) = XInputLib::load() else {
            return;
        };
        let mut mgr = HostGamepadManager::default();
        mgr.handle_input(&Input::GamepadConnect {
            slot: 0,
            name: "ViGEm Live Test".into(),
        });
        if !mgr.has_active() {
            eprintln!("ViGEmBus not installed; skipping live ViGEm X360 test");
            return;
        }

        // Wait briefly for Windows XUSB/XInput PnP enumeration of the new virtual controller.
        let mut xinput_idx = None;
        for _ in 0..40 {
            mgr.handle_input(&Input::GamepadState {
                slot: 0,
                buttons: btn::A | btn::RB,
                lx: 16000,
                ly: -12000,
                rx: -8000,
                ry: 20000,
                lt: 180,
                rt: 90,
            });
            for i in 0..4u32 {
                let mut st = XINPUT_STATE::default();
                if unsafe { (xinput.get_state)(i, &mut st) } == ERROR_SUCCESS_U32
                    && st.Gamepad.sThumbLX == 16000
                    && st.Gamepad.bLeftTrigger == 180
                {
                    xinput_idx = Some((i, st.Gamepad));
                    break;
                }
            }
            if xinput_idx.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let (idx, gp) = xinput_idx.expect("virtual ViGEmBus X360 pad must appear in XInput");
        assert_eq!(gp.wButtons.0 & 0x1200, 0x1200, "A + RB bits");
        assert_eq!(gp.sThumbLX, 16000);
        assert_eq!(gp.sThumbLY, 12000, "wire Y is inverted back to XInput Y");
        assert_eq!(gp.bLeftTrigger, 180);
        assert_eq!(gp.bRightTrigger, 90);

        // Trigger dual-motor rumble via XInputSetState and verify poll_rumble receives it!
        if let Some(set_state) = xinput.set_state {
            let vib = XINPUT_VIBRATION {
                wLeftMotorSpeed: 0xC000,
                wRightMotorSpeed: 0x4000,
            };
            unsafe {
                let _ = set_state(idx, &vib);
            }
            let mut got_rumble = None;
            for _ in 0..40 {
                for (slot, strong, weak) in mgr.poll_rumble() {
                    if slot == 0 && (strong > 0 || weak > 0) {
                        got_rumble = Some((strong, weak));
                    }
                }
                if got_rumble.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let (strong, weak) = got_rumble.expect("ViGEmBus must deliver XInput rumble to poll_rumble()");
            assert!(strong > 0xA000 && weak > 0x2000, "got strong={strong} weak={weak}");

            // Stop rumble cleanly
            let zero = XINPUT_VIBRATION::default();
            unsafe {
                let _ = set_state(idx, &zero);
            }
        }

        mgr.handle_input(&Input::GamepadDisconnect { slot: 0 });
        assert!(!mgr.has_active());
    }
}
