//! Windows gamepad backends:
//! - Viewer: XInput (`xinput1_4.dll` / `xinput9_1_0.dll`) hotplug polling (up to 4 slots) +
//!   dual-motor rumble via `XInputSetState`, inverting Y axes to match `iroh-view`'s wire format.
//! - Host: Dynamic `ViGEmClient.dll` virtual Xbox 360 controllers when ViGEmBus is installed,
//!   degrading cleanly without error when absent.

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
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, FreeLibrary, HANDLE, HMODULE},
        System::{
            LibraryLoader::{GetProcAddress, LoadLibraryA},
            Threading::{CreateEventW, SetEvent, WaitForSingleObject},
        },
        UI::Input::XboxController::{
            XINPUT_GAMEPAD, XINPUT_STATE, XINPUT_VIBRATION,
        },
    },
    core::PCSTR,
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
                            get_state: std::mem::transmute(gs),
                            set_state: ss.map(|f| std::mem::transmute(f)),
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

        let stop_w = stop.clone();
        let focused_w = focused.clone();
        let rumble_w = rumble_queue.clone();
        let wake_w = wake.clone();

        let thread = std::thread::Builder::new()
            .name("gamepad-xinput".into())
            .spawn(move || {
                xinput_loop(stop_w, focused_w, rumble_w, wake_w, commands);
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
        let prev = self.focused.swap(is_focused, Ordering::AcqRel);
        if prev != is_focused {
            self.wake.signal();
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

fn xinput_loop(
    stop: Arc<AtomicBool>,
    focused: Arc<AtomicBool>,
    rumble_queue: Arc<Mutex<VecDeque<(u8, u16, u16)>>>,
    wake: Arc<WakeEvent>,
    commands: tokio::sync::mpsc::Sender<ClientMessage>,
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
            // Stop rumble and neutralize held inputs when viewer loses focus.
            for slot in 0..MAX_GAMEPAD_SLOTS {
                if connected[slot] {
                    if let Some(set_state) = xinput.set_state {
                        let vib = XINPUT_VIBRATION {
                            wLeftMotorSpeed: 0,
                            wRightMotorSpeed: 0,
                        };
                        unsafe {
                            let _ = set_state(slot as u32, &vib);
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
// Host: Optional dynamic ViGEmBus (`ViGEmClient.dll`) virtual Xbox 360 pads
// ============================================================================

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

type FnVigemAlloc = unsafe extern "C" fn() -> *mut c_void;
type FnVigemFree = unsafe extern "C" fn(*mut c_void);
type FnVigemConnect = unsafe extern "C" fn(*mut c_void) -> u32;
type FnVigemDisconnect = unsafe extern "C" fn(*mut c_void);
type FnVigemTargetX360Alloc = unsafe extern "C" fn() -> *mut c_void;
type FnVigemTargetFree = unsafe extern "C" fn(*mut c_void);
type FnVigemTargetAdd = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
type FnVigemTargetRemove = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
type FnVigemTargetX360Update = unsafe extern "C" fn(*mut c_void, *mut c_void, XusbReport) -> u32;

const VIGEM_ERROR_NONE: u32 = 0x2000_0000;

struct VigemClient {
    module: HMODULE,
    client: *mut c_void,
    free_client: FnVigemFree,
    disconnect: FnVigemDisconnect,
    target_alloc: FnVigemTargetX360Alloc,
    target_free: FnVigemTargetFree,
    target_add: FnVigemTargetAdd,
    target_remove: FnVigemTargetRemove,
    target_update: FnVigemTargetX360Update,
}

unsafe impl Send for VigemClient {}

impl VigemClient {
    fn open() -> Option<Self> {
        unsafe {
            let module = LoadLibraryA(PCSTR(c"ViGEmClient.dll".as_ptr().cast())).ok()?;
            let load_sym = |name: &std::ffi::CStr| {
                GetProcAddress(module, PCSTR(name.as_ptr().cast()))
            };
            let (
                Some(alloc),
                Some(free_client),
                Some(connect),
                Some(disconnect),
                Some(target_alloc),
                Some(target_free),
                Some(target_add),
                Some(target_remove),
                Some(target_update),
            ) = (
                load_sym(c"vigem_alloc"),
                load_sym(c"vigem_free"),
                load_sym(c"vigem_connect"),
                load_sym(c"vigem_disconnect"),
                load_sym(c"vigem_target_x360_alloc"),
                load_sym(c"vigem_target_free"),
                load_sym(c"vigem_target_add"),
                load_sym(c"vigem_target_remove"),
                load_sym(c"vigem_target_x360_update"),
            )
            else {
                let _ = FreeLibrary(module);
                return None;
            };
            let alloc: FnVigemAlloc = std::mem::transmute(alloc);
            let free_client: FnVigemFree = std::mem::transmute(free_client);
            let connect: FnVigemConnect = std::mem::transmute(connect);
            let disconnect: FnVigemDisconnect = std::mem::transmute(disconnect);
            let client = alloc();
            if client.is_null() {
                let _ = FreeLibrary(module);
                return None;
            }
            if connect(client) != VIGEM_ERROR_NONE {
                free_client(client);
                let _ = FreeLibrary(module);
                return None;
            }
            Some(Self {
                module,
                client,
                free_client,
                disconnect,
                target_alloc: std::mem::transmute(target_alloc),
                target_free: std::mem::transmute(target_free),
                target_add: std::mem::transmute(target_add),
                target_remove: std::mem::transmute(target_remove),
                target_update: std::mem::transmute(target_update),
            })
        }
    }
}

impl Drop for VigemClient {
    fn drop(&mut self) {
        unsafe {
            (self.disconnect)(self.client);
            (self.free_client)(self.client);
            let _ = FreeLibrary(self.module);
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
    vigem: Option<VigemClient>,
    targets: [Option<*mut c_void>; MAX_GAMEPAD_SLOTS],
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
                if self.vigem.is_none() {
                    self.vigem = VigemClient::open();
                }
                let Some(v) = &self.vigem else {
                    if !self.warned_unavailable {
                        self.warned_unavailable = true;
                        eprintln!(
                            "Virtual gamepad unavailable on Windows host \
                             (install ViGEmBus + ViGEmClient.dll for virtual Xbox 360 pads)"
                        );
                    }
                    return None;
                };
                unsafe {
                    let target = (v.target_alloc)();
                    if !target.is_null() && (v.target_add)(v.client, target) == VIGEM_ERROR_NONE {
                        eprintln!("Virtual Xbox 360 gamepad connected via ViGEmBus: slot {slot} ({name})");
                        self.targets[idx] = Some(target);
                    } else if !target.is_null() {
                        (v.target_free)(target);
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
                if let (Some(v), Some(Some(target))) = (&self.vigem, self.targets.get(idx)) {
                    let report = snapshot_to_xusb(GamepadSnapshot {
                        buttons: *buttons,
                        lx: *lx,
                        ly: *ly,
                        rx: *rx,
                        ry: *ry,
                        lt: *lt,
                        rt: *rt,
                    });
                    unsafe {
                        let _ = (v.target_update)(v.client, *target, report);
                    }
                }
                None
            }
            Input::GamepadDisconnect { slot } => {
                let idx = usize::from(*slot);
                if let (Some(v), Some(slot_ref)) = (&self.vigem, self.targets.get_mut(idx))
                    && let Some(target) = slot_ref.take()
                {
                    unsafe {
                        let _ = (v.target_remove)(v.client, target);
                        (v.target_free)(target);
                    }
                    eprintln!("Virtual gamepad disconnected: slot {slot}");
                }
                None
            }
            Input::ReleaseAll => {
                if let Some(v) = &self.vigem {
                    let neutral = XusbReport::default();
                    for target in self.targets.iter().flatten() {
                        unsafe {
                            let _ = (v.target_update)(v.client, *target, neutral);
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    pub fn poll_rumble(&mut self) -> Vec<(u8, u16, u16)> {
        Vec::new()
    }
}

impl Drop for HostGamepadManager {
    fn drop(&mut self) {
        if let Some(v) = &self.vigem {
            for slot_ref in &mut self.targets {
                if let Some(target) = slot_ref.take() {
                    unsafe {
                        let _ = (v.target_remove)(v.client, target);
                        (v.target_free)(target);
                    }
                }
            }
        }
    }
}
